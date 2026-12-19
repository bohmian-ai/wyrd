use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use arrow::array::{Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions,
};
use vortex::array::IntoArray;
use vortex::array::arrays::VarBinViewArray;
use vortex::buffer::ByteBuffer;
use vortex::file::OpenOptionsSessionExt;
use vortex::io::runtime::BlockingRuntime;
use vortex::io::runtime::current::CurrentThreadRuntime;
use vortex::layout::LayoutRef;
use wyrd_spec::DataTenantId;

use super::{
    ArrowArrayRef, BifrostVortexWriter, PARQUET_FIELD_ID, PROCESS, SealedRun, VortexFile,
    VortexSeal, VortexWriterOptions, bifrost_session,
};
#[cfg(test)]
use super::{
    BULK_ROW_BLOCK_SIZE, KEY_IDENTITY, SealRefusal, SharedOnPairParsers, VORTEX_DICT_MAX_BYTES,
    VortexCompressionPreset, VortexEncodeRuntime, int_dict_scheme_id,
    resolve_encode_worker_count_from, storage_schema,
};

/// Whether `plan` evaluates its filter natively in a Vortex scan: a
/// Vortex source holds a predicate and no `FilterExec` remains above it.
///
/// `VortexSource` accepts a filter only when its expression converter
/// converts it, so an accepted filter runs in the Vortex scan.
pub fn filter_in_vortex_scan(plan: &dyn datafusion::physical_plan::ExecutionPlan) -> bool {
    fn walk(plan: &dyn datafusion::physical_plan::ExecutionPlan) -> (bool, bool) {
        use datafusion::datasource::physical_plan::FileScanConfig;
        use datafusion::datasource::source::DataSourceExec;
        let mut residual = plan
            .downcast_ref::<datafusion::physical_plan::filter::FilterExec>()
            .is_some();
        let mut native = plan
            .downcast_ref::<DataSourceExec>()
            .and_then(|exec| exec.data_source().downcast_ref::<FileScanConfig>())
            .and_then(|config| {
                config
                    .file_source
                    .downcast_ref::<vortex_datafusion::VortexSource>()
            })
            .is_some_and(|source| source.predicate().is_some());
        for child in plan.children() {
            let (child_residual, child_native) = walk(child.as_ref());
            residual |= child_residual;
            native |= child_native;
        }
        (residual, native)
    }
    walk(plan) == (false, true)
}

/// Exact min/max footer bounds `evidence` has converted to `DataFusion`
/// scalars, so a test can prove a path converts none.
pub static BOUND_CONVERSIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The object identity of every fixture object.
pub const FIXTURE_OBJECT: &str = "t.vortex";

/// Writes `batch` as the sealed fixture object for `tenant`, with Bloom
/// filters on `blooms`.
///
/// # Panics
/// Panics when the batch cannot be written.
pub fn write_sealed(batch: &RecordBatch, blooms: &[&str], tenant: DataTenantId) -> Vec<u8> {
    let blooms: Vec<String> = blooms.iter().map(|&column| column.to_owned()).collect();
    let mut writer =
        BifrostVortexWriter::try_new(Vec::new(), batch.schema_ref(), FIXTURE_OBJECT, &blooms)
            .expect("writer opens");
    writer.write(batch).expect("batch writes");
    writer.finish(tenant, None).expect("writer seals").2
}

/// Writes `batch` through the Bifrost writer but stores `segments` in
/// place of its seal, for a file whose seal is missing or forged.
///
/// # Panics
/// Panics when the batch cannot be written.
pub fn write_with_segments(
    batch: &RecordBatch,
    segments: Vec<(&'static str, ByteBuffer)>,
) -> Vec<u8> {
    let mut writer =
        BifrostVortexWriter::try_new(Vec::new(), batch.schema_ref(), FIXTURE_OBJECT, &[])
            .expect("writer opens");
    writer.write(batch).expect("batch writes");
    let BifrostVortexWriter {
        runtime,
        writer,
        sink,
        ..
    } = writer;
    runtime
        .block_on(writer.finish_with_metadata(segments))
        .expect("footer writes");
    Arc::try_unwrap(sink)
        .expect("the sink is released")
        .into_inner()
        .expect("the sink is not poisoned")
}

/// Opens `bytes` on a Bifrost session with its metadata segments.
///
/// # Panics
/// Panics when the file does not open.
pub fn open(bytes: Vec<u8>) -> vortex::file::VortexFile {
    bifrost_session(CurrentThreadRuntime::new().handle())
        .open_options()
        .include_metadata()
        .open_buffer(bytes)
        .expect("file opens")
}

/// A batch with a field ID on each column.
///
/// # Panics
///
/// Panics if the fixture columns do not form a valid batch.
pub fn batch() -> RecordBatch {
    let id = |field: Field, id: &str| {
        field.with_metadata(std::collections::HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_owned(),
        )]))
    };
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            id(Field::new("id", DataType::Int64, false), "1"),
            id(Field::new("name", DataType::Utf8, true), "2"),
        ])),
        vec![
            Arc::new(Int64Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec![Some("a"), None])),
        ],
    )
    .expect("batch")
}

/// A sealed file proves its tenant and yields its schema; a missing or
/// foreign tenant is a tenant refusal, and a missing or malformed schema
/// or identity segment is an invalid seal.
#[test]
fn seal_refuses_every_unproven_file() {
    let tenant = DataTenantId::new_v7();
    let batch = batch();
    let sealed = VortexSeal::read(&open(write_sealed(&batch, &["id"], tenant)), tenant)
        .expect("a sealed file proves its tenant");
    assert_eq!(sealed.schema().as_ref(), batch.schema().as_ref());
    assert!(matches!(
        VortexSeal::read(
            &open(write_sealed(&batch, &[], tenant)),
            DataTenantId::new_v7()
        ),
        Err(SealRefusal::Tenant(_))
    ));

    let segments = VortexSeal::new(&batch.schema(), FIXTURE_OBJECT.to_owned(), tenant, None)
        .segments()
        .expect("segments");
    let [tenant_segment, schema_segment, identity_segment]: [_; 3] = segments
        .try_into()
        .expect("seal without col_stats has 3 segments");
    for (segments, tenant_refusal) in [
        (vec![schema_segment.clone(), identity_segment.clone()], true),
        (vec![tenant_segment.clone(), schema_segment.clone()], false),
        (
            vec![tenant_segment.clone(), identity_segment.clone()],
            false,
        ),
        (
            vec![
                tenant_segment.clone(),
                schema_segment.clone(),
                (KEY_IDENTITY, ByteBuffer::copy_from(b"{\"tenant\":")),
            ],
            false,
        ),
    ] {
        let refusal = VortexSeal::read(&open(write_with_segments(&batch, segments)), tenant)
            .expect_err("an unproven file is refused");
        assert_eq!(
            matches!(refusal, SealRefusal::Tenant(_)),
            tenant_refusal,
            "{refusal}"
        );
    }
}

/// A seal verifies against exactly the object identity and schema it was
/// written for, and names the fact a reader expects differently.
#[test]
fn seal_verify_names_each_other_writing_fact() {
    let tenant = DataTenantId::new_v7();
    let batch = batch();
    let seal = VortexSeal::read(&open(write_sealed(&batch, &["id"], tenant)), tenant)
        .expect("a sealed file proves its tenant");
    seal.verify(FIXTURE_OBJECT, &batch.schema())
        .expect("the seal binds its own facts");
    assert!(matches!(
        seal.verify("u.vortex", &batch.schema()),
        Err(SealRefusal::Invalid(detail)) if detail.ends_with("object identity")
    ));
    let widened = Schema::new(vec![
        batch.schema().field(0).as_ref().clone(),
        batch
            .schema()
            .field(1)
            .as_ref()
            .clone()
            .with_nullable(false),
    ]);
    assert!(matches!(
        seal.verify(FIXTURE_OBJECT, &widened),
        Err(SealRefusal::Invalid(detail)) if detail.ends_with("schema")
    ));
}

/// `FixedSizeBinary` is stored as `Binary` with its field metadata.
#[test]
fn storage_schema_stores_fixed_size_binary_as_binary_with_metadata() {
    let field = Field::new("trace_id", DataType::FixedSizeBinary(16), false).with_metadata(
        std::collections::HashMap::from([(PARQUET_FIELD_ID.to_owned(), "7".to_owned())]),
    );
    let storage = storage_schema(&Schema::new(vec![field.clone()]));
    assert_eq!(storage.field(0), &field.with_data_type(DataType::Binary));
}

/// Summary of the physical encodings and layouts stored under one top-level
/// column of a written Vortex file.
#[derive(Debug, Default)]
pub struct ColumnEncodingSummary {
    has_zstd: bool,
    max_zstd_frame_values: u64,
    dict_layout_count: usize,
    has_onpair: bool,
    has_fsst: bool,
}

impl ColumnEncodingSummary {
    /// Returns `true` when at least one `vortex.dict` layout was observed
    /// under this column.
    pub const fn has_dict_layout(&self) -> bool {
        self.dict_layout_count > 0
    }
}

/// Inspects every layout node and decoded flat segment under top-level
/// `column` in `file`.
///
/// # Panics
///
/// Panics if `column` is absent or a segment of it fails to decode.
pub fn inspect_column_encodings(file: &VortexFile, column: &str) -> ColumnEncodingSummary {
    use vortex::array::serde::SerializedArray;
    use vortex::encodings::zstd::Zstd;
    use vortex::layout::layouts::dict::Dict;
    use vortex::layout::layouts::flat::Flat;

    fn walk_array(array: &vortex::array::ArrayRef, summary: &mut ColumnEncodingSummary) {
        #[derive(prost::Message)]
        struct FrameProbe {
            #[prost(uint64, tag = "1")]
            _uncompressed_size: u64,
            #[prost(uint64, tag = "2")]
            n_values: u64,
        }

        match array.encoding_id().as_str() {
            "vortex.onpair" => summary.has_onpair = true,
            "vortex.fsst" => summary.has_fsst = true,
            _ => {}
        }
        if let Some(zstd) = array.as_opt::<Zstd>() {
            summary.has_zstd = true;
            let validity = zstd.validity().expect("zstd validity");
            let parts = zstd.data().clone().into_parts(validity);
            for frame in parts.metadata.frames() {
                let encoded = prost::Message::encode_to_vec(frame);
                let probe =
                    <FrameProbe as prost::Message>::decode(encoded.as_slice()).expect("probe");
                summary.max_zstd_frame_values = summary.max_zstd_frame_values.max(probe.n_values);
            }
        }
        for child in array.children() {
            walk_array(&child, summary);
        }
    }

    let runtime = CurrentThreadRuntime::new();
    let footer = file.footer();
    let index = footer
        .dtype()
        .as_struct_fields_opt()
        .and_then(|fields| fields.find(column))
        .expect("column present in footer");
    let column_layout = footer
        .layout()
        .children()
        .expect("root children")
        .get(index)
        .cloned()
        .expect("column layout");

    let mut summary = ColumnEncodingSummary::default();
    for node in column_layout.depth_first_traversal() {
        let node = node.expect("layout node");
        if node.as_opt::<Dict>().is_some() {
            summary.dict_layout_count += 1;
        }
        if let Some(flat) = node.as_opt::<Flat>() {
            let segment = runtime
                .block_on(file.segment_source().request(flat.segment_id()))
                .expect("flat segment");
            let parts = if let Some(array_tree) = flat.array_tree().cloned() {
                SerializedArray::from_flatbuffer_and_segment(array_tree, segment)
                    .expect("flat parts from tree")
            } else {
                SerializedArray::try_from(segment).expect("flat parts from segment")
            };
            let array = parts
                .decode(
                    flat.dtype(),
                    usize::try_from(flat.row_count()).expect("row count"),
                    flat.array_ctx(),
                    file.session(),
                )
                .expect("decode flat array");
            walk_array(&array, &mut summary);
        }
    }
    summary
}

/// Builds the field-ID-tagged schema of [`mixed_telemetry_batch`].
pub fn mixed_telemetry_schema() -> SchemaRef {
    use arrow::datatypes::TimeUnit;

    let id = |field: Field, id: &str| {
        field.with_metadata(std::collections::HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_owned(),
        )]))
    };
    Arc::new(Schema::new(vec![
        id(
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Nanosecond, None),
                false,
            ),
            "1",
        ),
        id(Field::new("url", DataType::Utf8, false), "2"),
        id(Field::new("trace_label", DataType::Utf8, false), "3"),
        id(Field::new("short_str", DataType::Utf8, false), "4"),
        id(
            Field::new("trace_id", DataType::FixedSizeBinary(16), false),
            "5",
        ),
        id(Field::new("status_code", DataType::Int64, false), "6"),
        id(Field::new("payload", DataType::Utf8, true), "7"),
        id(Field::new("referer", DataType::Utf8, true), "8"),
    ]))
}

/// Builds a mixed telemetry batch with repeating timestamps, long sort-key
/// and Bloom-key strings, short strings, medium analytical strings
/// (`~180 B`, below the `512 B` Zstd threshold), `FixedSizeBinary`,
/// integers, and a long UTF-8 payload (`>= 64 KiB`, `>= 512 B` average,
/// `> 1024` rows).
///
/// # Panics
///
/// Panics if the fixture columns do not form a valid batch.
pub fn mixed_telemetry_batch(rows: usize) -> RecordBatch {
    use arrow::array::{FixedSizeBinaryArray, TimestampNanosecondArray};

    let schema = mixed_telemetry_schema();

    // Repeating timestamps (only 4 distinct values) so a dict probe would
    // dictionary-encode `event_time` unless dictionary probing is disabled.
    let event_time = TimestampNanosecondArray::from(
        (0..rows)
            .map(|i| {
                1_700_000_000_000_000_000_i64
                    + i64::try_from((i % 4) * 1_000).expect("offset below 4_000 fits in i64")
            })
            .collect::<Vec<_>>(),
    );
    let url = StringArray::from(
        (0..rows)
            .map(|i| {
                format!(
                    "https://service.wyrd.internal/api/v1/traces/partition-{:04}/request-{:08}/detail?region=us-east-1&env=prod-cluster-alpha",
                    i % 97,
                    i
                )
            })
            .collect::<Vec<_>>(),
    );
    let trace_label = StringArray::from(
        (0..rows)
            .map(|i| {
                format!(
                    "span-correlation-envelope-tenant-alpha-worker-{:04}-sequence-{:08}-verification-trace-payload-key-padding",
                    i % 89,
                    i
                )
            })
            .collect::<Vec<_>>(),
    );
    let short_str = StringArray::from((0..rows).map(|i| format!("svc-{i:04}")).collect::<Vec<_>>());
    let trace_id = FixedSizeBinaryArray::try_from_iter((0..rows).map(|i| {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&(i as u64).to_le_bytes());
        bytes[8..].copy_from_slice(&((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
        bytes
    }))
    .expect("trace_id");
    let status_code = Int64Array::from(
        (0..rows)
            .map(|i| 200 + i64::try_from(i % 5).expect("remainder below 5 fits in i64"))
            .collect::<Vec<_>>(),
    );
    // >= 256 B unique JSON blobs so selective Zstd engages under Balanced.
    let payload = StringArray::from(
        (0..rows)
            .map(|i| {
                Some(format!(
                    "{{\"event_id\":{i},\"service\":\"wyrd-verifier\",\"stage\":\"evaluate\",\"shard\":{shard:04},\"message\":\"observed model output deviated from declared contract expectation on checkpoint shard {shard:04} with detailed structured diagnostic trace context\",\"diagnostics\":\"verifier=contract-v4 policy=strict-assurance tenant_scope=prod-us-east-1-cluster-alpha prompt_hash=sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 artifact_lineage=model-v3.2.1/eval-suite-2026-12/case-{i:08} remediation=inspect-evidence-thread-and-replay-with-pinned-seed\"}}",
                    shard = i % 64,
                ))
            })
            .collect::<Vec<_>>(),
    );
    // ~140 B analytical strings (between 64 B and 256 B) that must stay on
    // OnPair rather than Zstd even when non-key and non-dictionary.
    let referer = StringArray::from(
        (0..rows)
            .map(|i| {
                Some(format!(
                    "https://analytics.wyrd.internal/dashboards/tenant-{:03}/runs/run-{:08}/comparison?filter=drift&window=24h&sort=severity&page={}",
                    i % 127,
                    i,
                    i % 19
                ))
            })
            .collect::<Vec<_>>(),
    );

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(event_time),
            Arc::new(url),
            Arc::new(trace_label),
            Arc::new(short_str),
            Arc::new(trace_id),
            Arc::new(status_code),
            Arc::new(payload),
            Arc::new(referer),
        ],
    )
    .expect("mixed telemetry batch")
}

/// Writes `batch` using `options` into a temporary file, reads it back
/// through [`SealedRun`], and asserts exact column-by-column equality.
///
/// # Panics
///
/// Panics if the write or read fails or any column differs after the round trip.
pub fn write_and_round_trip(
    batch: &RecordBatch,
    options: VortexWriterOptions<'_>,
    tenant: DataTenantId,
) -> (VortexFile, VortexSeal) {
    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        FIXTURE_OBJECT,
        options,
    )
    .expect("writer opens");
    writer.write(batch).expect("batch writes");
    let (_, seal, bytes) = writer.finish(tenant, None).expect("writer seals");

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("roundtrip.vortex");
    std::fs::write(&path, &bytes).expect("write temp file");
    let run = SealedRun::open(&path, tenant).expect("open sealed run");
    assert_eq!(run.seal().identity(), seal.identity());
    let decoded: Vec<RecordBatch> = run
        .into_batches(None, 4_096)
        .expect("plan scan")
        .collect::<Result<Vec<_>, _>>()
        .expect("decode batches");
    let combined = arrow::compute::concat_batches(batch.schema_ref(), &decoded)
        .expect("concat decoded batches");
    assert_eq!(combined.num_rows(), batch.num_rows());
    assert_eq!(combined.num_columns(), batch.num_columns());
    for col in 0..batch.num_columns() {
        assert_eq!(
            combined.column(col).as_ref(),
            batch.column(col).as_ref(),
            "column {} round-trip mismatch",
            batch.schema().field(col).name()
        );
    }

    let file = open(bytes);
    let read_seal = VortexSeal::read(&file, tenant).expect("read seal");
    (file, read_seal)
}

#[test]
fn default_writer_does_not_zstd_short_strings_or_binary() {
    let tenant = DataTenantId::new_v7();
    let batch = mixed_telemetry_batch(3_000);
    let bytes = write_sealed(&batch, &["trace_label"], tenant);
    let file = open(bytes);

    let short_str = inspect_column_encodings(&file, "short_str");
    let trace_id = inspect_column_encodings(&file, "trace_id");
    assert!(
        !short_str.has_zstd,
        "short strings must not use Zstd under default balanced preset"
    );
    assert!(
        !trace_id.has_zstd,
        "FixedSizeBinary must not use Zstd under default balanced preset"
    );
}

#[test]
fn balanced_selective_zstd_exempts_keys_blooms_short_strings_binary_and_time() {
    let tenant = DataTenantId::new_v7();
    let batch = mixed_telemetry_batch(3_000);
    let sort_keys = vec!["url".to_owned()];
    let bloom_columns = vec!["trace_label".to_owned()];
    let (file, seal) = write_and_round_trip(
        &batch,
        VortexWriterOptions {
            time_column: Some("event_time"),
            sort_keys: &sort_keys,
            bloom_columns: &bloom_columns,
            row_block_size: None,
            compression_preset: Some(VortexCompressionPreset::Balanced),
            ..Default::default()
        },
        tenant,
    );

    assert_eq!(
        seal.identity().compression_preset,
        Some(VortexCompressionPreset::Balanced)
    );

    let payload = inspect_column_encodings(&file, "payload");
    assert!(
        payload.has_zstd,
        "long non-key UTF-8 payload (>= 256 B) must use vortex.zstd under balanced"
    );
    assert!(
        payload.max_zstd_frame_values > 0 && payload.max_zstd_frame_values <= 2_048,
        "balanced Zstd frames must stay <= 2048 values, got {}",
        payload.max_zstd_frame_values
    );

    for exempt_col in [
        "url",
        "trace_label",
        "short_str",
        "referer",
        "trace_id",
        "status_code",
        "event_time",
    ] {
        let summary = inspect_column_encodings(&file, exempt_col);
        assert!(
            !summary.has_zstd,
            "column {exempt_col} must not use Zstd under balanced preset"
        );
    }
    let referer = inspect_column_encodings(&file, "referer");
    assert!(
        referer.has_onpair,
        "analytical ~140 B referer strings (< 256 B threshold) must stay on OnPair"
    );

    let event_time = inspect_column_encodings(&file, "event_time");
    assert!(
        !event_time.has_dict_layout(),
        "time_column must skip dictionary probing"
    );
}

#[test]
fn native_preset_emits_zero_zstd_and_records_seal_preset() {
    let tenant = DataTenantId::new_v7();
    let batch = mixed_telemetry_batch(3_000);
    let sort_keys = vec!["url".to_owned()];
    let bloom_columns = vec!["trace_label".to_owned()];
    let (file, seal) = write_and_round_trip(
        &batch,
        VortexWriterOptions {
            time_column: Some("event_time"),
            sort_keys: &sort_keys,
            bloom_columns: &bloom_columns,
            row_block_size: None,
            compression_preset: Some(VortexCompressionPreset::Native),
            ..Default::default()
        },
        tenant,
    );

    assert_eq!(
        seal.identity().compression_preset,
        Some(VortexCompressionPreset::Native)
    );
    for field in batch.schema().fields() {
        let summary = inspect_column_encodings(&file, field.name());
        assert!(
            !summary.has_zstd,
            "native preset must emit zero vortex.zstd (column {})",
            field.name()
        );
    }
    let event_time = inspect_column_encodings(&file, "event_time");
    assert!(
        !event_time.has_dict_layout(),
        "time_column must skip dictionary probing under native preset"
    );
}

#[test]
fn compact_preset_round_trips_and_records_seal_preset() {
    let tenant = DataTenantId::new_v7();
    let batch = mixed_telemetry_batch(3_000);
    let bloom_columns = vec!["trace_label".to_owned()];
    let (file, seal) = write_and_round_trip(
        &batch,
        VortexWriterOptions {
            time_column: Some("event_time"),
            sort_keys: &[],
            bloom_columns: &bloom_columns,
            row_block_size: None,
            compression_preset: Some(VortexCompressionPreset::Compact),
            ..Default::default()
        },
        tenant,
    );

    assert_eq!(
        seal.identity().compression_preset,
        Some(VortexCompressionPreset::Compact)
    );
    let payload = inspect_column_encodings(&file, "payload");
    assert!(
        payload.has_zstd,
        "compact preset compresses strings with Zstd"
    );
}

#[test]
fn preset_parsing_and_int_dict_scheme_resolution() {
    assert_eq!(
        VortexCompressionPreset::parse("balanced"),
        Some(VortexCompressionPreset::Balanced)
    );
    assert_eq!(
        VortexCompressionPreset::parse(" NATIVE "),
        Some(VortexCompressionPreset::Native)
    );
    assert_eq!(
        VortexCompressionPreset::parse("Compact"),
        Some(VortexCompressionPreset::Compact)
    );
    assert_eq!(VortexCompressionPreset::parse("invalid"), None);
    assert_eq!(VortexCompressionPreset::Balanced.as_str(), "balanced");
    assert_eq!(VortexCompressionPreset::Native.as_str(), "native");
    assert_eq!(VortexCompressionPreset::Compact.as_str(), "compact");

    let runtime = CurrentThreadRuntime::new();
    let session = bifrost_session(runtime.handle());
    assert!(
        int_dict_scheme_id(&session).is_some(),
        "session must expose vortex.int.dict for balanced data-compressor exclusion"
    );
}

#[test]
fn time_column_overlapping_sort_keys_does_not_conflict() {
    let batch = mixed_telemetry_batch(64);
    let sort_keys = vec![
        "ts".to_owned(),
        "short_str".to_owned(),
        "short_str".to_owned(),
    ];
    let (_file, _seal) = write_and_round_trip(
        &batch,
        VortexWriterOptions {
            time_column: Some("ts"),
            sort_keys: &sort_keys,
            bloom_columns: &[],
            row_block_size: Some(32),
            compression_preset: None,
            ..Default::default()
        },
        DataTenantId::new_v7(),
    );
}

#[test]
fn high_cardinality_url_dict_coalesces_and_preserves_lightweight_values() {
    let tenant = DataTenantId::new_v7();
    let rows = 16_384;
    // 3,500 distinct ~100-byte URLs (~406 KiB uncompressed dictionary bytes)
    // exceed the old 256 KiB dictionary budget and fit inside the 2 MiB
    // budget, so they coalesce into a single DictLayout while keeping
    // OnPair/FSST values (never Zstd) under Balanced.
    let url_distinct = 3_500;
    let schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("payload", DataType::Utf8, true),
    ]));
    let url = StringArray::from(
        (0..rows)
            .map(|i| {
                let id = i % url_distinct;
                format!(
                    "https://news.example.org/articles/section-{:02}/topic-{:03}/story-{:05}?utm_source=feed&ref=home",
                    id % 25,
                    id % 250,
                    id
                )
            })
            .collect::<Vec<_>>(),
    );
    let region = StringArray::from(
        (0..rows)
            .map(|i| format!("region-{:02}", i % 64))
            .collect::<Vec<_>>(),
    );
    let payload = StringArray::from(
        (0..rows)
            .map(|i| {
                Some(format!(
                    "{{\"event_id\":{i},\"service\":\"wyrd-verifier\",\"stage\":\"evaluate\",\"shard\":{shard:04},\"message\":\"unique diagnostic payload for non-dictionary fallback zstd coverage shard {shard:04} with detailed structured diagnostic trace context\",\"diagnostics\":\"verifier=contract-v4 policy=strict-assurance tenant_scope=prod-us-east-1-cluster-alpha prompt_hash=sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 artifact_lineage=model-v3.2.1/eval-suite-2026-12/case-{i:08} remediation=inspect-evidence-thread-and-replay-with-pinned-seed-extra-context-padding\"}}",
                    shard = i % 64,
                ))
            })
            .collect::<Vec<_>>(),
    );
    let batch = RecordBatch::try_new(
        schema,
        vec![Arc::new(url), Arc::new(region), Arc::new(payload)],
    )
    .expect("url coalescing batch");

    let (file, _seal) = write_and_round_trip(
        &batch,
        VortexWriterOptions {
            time_column: None,
            sort_keys: &[],
            bloom_columns: &[],
            row_block_size: None,
            compression_preset: Some(VortexCompressionPreset::Balanced),
            ..Default::default()
        },
        tenant,
    );

    let url_summary = inspect_column_encodings(&file, "url");
    assert!(
        url_summary.has_dict_layout(),
        "repeating URLs must stay dictionary-encoded"
    );
    assert_eq!(
        url_summary.dict_layout_count, 1,
        "3,500 distinct ~100B URLs (~406 KiB) must coalesce into a single 2 MiB dictionary"
    );
    assert!(
        !url_summary.has_zstd,
        "dictionary-encoded URL values must stay on lightweight OnPair/FSST rather than Zstd"
    );
    assert!(
        url_summary.has_onpair || url_summary.has_fsst,
        "dictionary-encoded URL values must use OnPair or FSST compressed string encoding"
    );

    let region_summary = inspect_column_encodings(&file, "region");
    assert!(
        region_summary.has_dict_layout(),
        "low-cardinality region strings must stay dictionary-encoded"
    );
    assert_eq!(
        region_summary.dict_layout_count, 1,
        "low-cardinality region strings must remain a single file-wide dictionary"
    );
    assert!(
        !region_summary.has_zstd,
        "low-cardinality region strings must not use Zstd"
    );

    let payload_summary = inspect_column_encodings(&file, "payload");
    assert!(
        !payload_summary.has_dict_layout(),
        "unique long JSON payload must fall back out of dictionary encoding"
    );
    assert!(
        payload_summary.has_zstd,
        "unique long JSON payload fallback must still use selective Zstd under balanced"
    );
    assert!(
        payload_summary.max_zstd_frame_values > 0 && payload_summary.max_zstd_frame_values <= 2_048,
        "balanced Zstd frames must stay <= 2048 values, got {}",
        payload_summary.max_zstd_frame_values
    );
}

/// Collects every [`vortex_onpair::OnPairArray`] stored under top-level
/// `column` in `file` (including inside `Dict` value segments and raw
/// fallback segments, excluding zone-map statistics segments).
///
/// # Panics
///
/// Panics if `column` is absent or a segment of it fails to decode.
pub fn collect_column_onpair_arrays(
    run: &SealedRun,
    column: &str,
) -> Vec<vortex_onpair::OnPairArray> {
    use vortex::array::serde::SerializedArray;
    use vortex::layout::layouts::flat::Flat;
    use vortex::layout::layouts::zoned::Zoned;
    use vortex_onpair::OnPair;

    fn walk_array(array: &vortex::array::ArrayRef, out: &mut Vec<vortex_onpair::OnPairArray>) {
        if let Some(onpair) = array.as_opt::<OnPair>() {
            out.push(onpair.into_owned());
        }
        for child in array.children() {
            walk_array(&child, out);
        }
    }

    fn walk_layout(
        layout: &vortex::layout::LayoutRef,
        file: &VortexFile,
        runtime: &CurrentThreadRuntime,
        out: &mut Vec<vortex_onpair::OnPairArray>,
    ) {
        // Skip Zoned's stats child (child 1) so we inspect only data/dict segments.
        if layout.as_opt::<Zoned>().is_some() {
            let data_child = layout.children().expect("zoned children").remove(0);
            walk_layout(&data_child, file, runtime, out);
            return;
        }
        if let Some(flat) = layout.as_opt::<Flat>() {
            let segment = runtime
                .block_on(file.segment_source().request(flat.segment_id()))
                .expect("flat segment");
            let parts = if let Some(array_tree) = flat.array_tree().cloned() {
                SerializedArray::from_flatbuffer_and_segment(array_tree, segment)
                    .expect("flat parts from tree")
            } else {
                SerializedArray::try_from(segment).expect("flat parts from segment")
            };
            let array = parts
                .decode(
                    flat.dtype(),
                    usize::try_from(flat.row_count()).expect("row count"),
                    flat.array_ctx(),
                    file.session(),
                )
                .expect("decode flat array");
            walk_array(&array, out);
            return;
        }
        for child in layout.children().expect("layout children") {
            walk_layout(&child, file, runtime, out);
        }
    }

    let file = &run.file;
    let footer = file.footer();
    let index = footer
        .dtype()
        .as_struct_fields_opt()
        .and_then(|fields| fields.find(column))
        .expect("column present in footer");
    let column_layout = footer
        .layout()
        .children()
        .expect("root children")
        .get(index)
        .cloned()
        .expect("column layout");

    let mut out = Vec::new();
    walk_layout(&column_layout, file, &run.runtime, &mut out);
    out
}

/// Verifies that column-parallel [`BifrostVortexWriter`] output preserves
/// exact schema, rows, and null bitmaps across wide mixed-type batches and
/// compresses emitted `OnPair` child arrays through BtrBlocks.
///
/// # Panics
///
/// Panics if writing, sealing, reopening, decoding, or any schema, row,
/// null, or `OnPair` child-compression assertion fails.
/// Builds the wide nullable schema of
/// `column_parallel_writer_preserves_exact_schema_rows_and_nulls`: eight
/// `Int64`, four `Float64`, four `Boolean`, and two UTF-8 columns.
pub fn wide_parallel_schema() -> SchemaRef {
    let mut fields = Vec::new();
    for idx in 0..8 {
        fields.push(Field::new(format!("i64_{idx}"), DataType::Int64, true));
    }
    for idx in 0..4 {
        fields.push(Field::new(format!("f64_{idx}"), DataType::Float64, true));
    }
    for idx in 0..4 {
        fields.push(Field::new(format!("flag_{idx}"), DataType::Boolean, true));
    }
    fields.push(Field::new("low_card_str", DataType::Utf8, true));
    fields.push(Field::new("url_col", DataType::Utf8, true));
    Arc::new(Schema::new(fields))
}

/// Builds rows `start..start + len` of [`wide_parallel_schema`] with
/// per-column null patterns, low-cardinality regions, and long URLs.
///
/// # Panics
///
/// Panics if an index overflows `i64` or the batch does not match `schema`.
pub fn wide_parallel_batch(schema: &SchemaRef, start: usize, len: usize) -> RecordBatch {
    use arrow::array::{BooleanArray, Float64Array, Int64Array, StringArray};

    let mut cols: Vec<ArrowArrayRef> = Vec::with_capacity(schema.fields().len());
    for c in 0..8 {
        let values: Vec<Option<i64>> = (start..start + len)
            .map(|r| {
                if (r + c) % 11 == 0 {
                    None
                } else {
                    let r_i64 = i64::try_from(r).expect("row index fits i64");
                    let c_i64 = i64::try_from(c).expect("col index fits i64");
                    Some((r_i64 * 31) ^ (c_i64 * 17))
                }
            })
            .collect();
        cols.push(Arc::new(Int64Array::from(values)));
    }
    for c in 0..4 {
        let values: Vec<Option<f64>> = (start..start + len)
            .map(|r| {
                if (r + c) % 13 == 0 {
                    None
                } else {
                    Some((r as f64) * 0.25 + (c as f64))
                }
            })
            .collect();
        cols.push(Arc::new(Float64Array::from(values)));
    }
    for c in 0..4 {
        let values: Vec<Option<bool>> = (start..start + len)
            .map(|r| {
                if (r + c) % 7 == 0 {
                    None
                } else {
                    Some((r + c) % 2 == 0)
                }
            })
            .collect();
        cols.push(Arc::new(BooleanArray::from(values)));
    }
    let low_card: Vec<Option<&str>> = (start..start + len)
        .map(|r| match r % 5 {
            0 => None,
            1 => Some("us-east-1"),
            2 => Some("eu-west-1"),
            3 => Some("ap-south-1"),
            _ => Some("us-west-2"),
        })
        .collect();
    cols.push(Arc::new(StringArray::from(low_card)));

    let urls: Vec<Option<String>> = (start..start + len)
        .map(|r| {
            if r % 19 == 0 {
                None
            } else {
                Some(format!(
                    "https://analytics.wyrd.internal/v1/tenants/tenant-{:02}/runs/run-{r:06}/spans?region=us-east-1&mode=verify",
                    r % 16
                ))
            }
        })
        .collect();
    cols.push(Arc::new(StringArray::from(urls)));

    RecordBatch::try_new(Arc::clone(schema), cols).expect("valid batch")
}

#[test]
fn column_parallel_writer_preserves_exact_schema_rows_and_nulls() {
    let tenant = DataTenantId::new_v7();
    let schema = wide_parallel_schema();

    let total_rows = 2_048_usize;
    let build_batch = |start: usize, len: usize| wide_parallel_batch(&schema, start, len);

    let batches = vec![
        build_batch(0, 700),
        build_batch(700, 648),
        build_batch(1_348, 700),
    ];
    let expected =
        arrow::compute::concat_batches(&schema, &batches).expect("concat expected batches");
    assert_eq!(expected.num_rows(), total_rows);

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("parallel_wide.vortex");
    let file = std::fs::File::create(&path).expect("create file");
    let mut writer = BifrostVortexWriter::try_new_with_options(
        file,
        &schema,
        FIXTURE_OBJECT,
        VortexWriterOptions {
            time_column: Some("i64_0"),
            compression_preset: Some(VortexCompressionPreset::Balanced),
            row_block_size: Some(BULK_ROW_BLOCK_SIZE),
            parallel_encode: true,
            ..Default::default()
        },
    )
    .expect("open parallel writer");
    for batch in &batches {
        writer.write(batch).expect("write batch");
    }
    writer.finish(tenant, None).expect("finish parallel writer");

    let run = SealedRun::open(&path, tenant).expect("open written file");
    assert_eq!(run.seal().schema().fields(), schema.fields());

    // Any OnPair arrays emitted by BtrBlocks must have compressed children
    // (never raw uncompressed bypass children).
    let onpair_arrays = collect_column_onpair_arrays(&run, "url_col");
    for onpair in &onpair_arrays {
        let children = onpair.as_ref().children();
        assert!(
            children
                .iter()
                .any(|child| child.encoding_id().as_ref() != "vortex.primitive"),
            "OnPair array emitted via BtrBlocks must compress child arrays, got {:?}",
            children
                .iter()
                .map(|c| c.encoding_id().to_string())
                .collect::<Vec<_>>()
        );
    }

    let decoded: Vec<RecordBatch> = run
        .into_batches(None, 512)
        .expect("plan batches")
        .collect::<Result<Vec<_>, _>>()
        .expect("decode batches");
    let actual = arrow::compute::concat_batches(&schema, &decoded).expect("concat decoded");
    assert_eq!(actual.num_rows(), expected.num_rows());
    assert_eq!(actual.num_columns(), expected.num_columns());
    for col_idx in 0..expected.num_columns() {
        assert_eq!(
            actual.column(col_idx).as_ref(),
            expected.column(col_idx).as_ref(),
            "column {} ({}) must match bit-for-bit",
            col_idx,
            schema.field(col_idx).name()
        );
    }
}

/// Counts `vortex.dict` layouts under `column` (ignoring `Zoned` stats children).
///
/// # Panics
///
/// Panics if the root layout is not a struct layout, if `column` is missing,
/// or if reading layout children fails.
pub fn count_column_dict_layouts(file: &VortexFile, column: &str) -> usize {
    use vortex::layout::layouts::zoned::Zoned;

    /// Recursively counts `vortex.dict` nodes beneath `layout`, descending
    /// only into the data child of `Zoned` wrappers.
    ///
    /// # Panics
    ///
    /// Panics if `layout.children()` returns an error.
    fn walk(layout: &vortex::layout::LayoutRef) -> usize {
        if layout.as_opt::<Zoned>().is_some() {
            let data_child = layout.children().expect("zoned children").remove(0);
            return walk(&data_child);
        }
        let self_count = usize::from(layout.encoding_id().as_ref() == "vortex.dict");
        let child_count: usize = layout
            .children()
            .expect("layout children")
            .iter()
            .map(walk)
            .sum();
        self_count + child_count
    }

    let footer = file.footer();
    let index = footer
        .dtype()
        .as_struct_fields_opt()
        .and_then(|fields| fields.find(column))
        .expect("column present in footer");
    let column_layout = footer
        .layout()
        .children()
        .expect("root children")
        .get(index)
        .cloned()
        .expect("column layout");
    walk(&column_layout)
}

/// Builds one batch of `shared_onpair_parsers_identical_fingerprint_and_no_dict_probe_abort`:
/// shared and per-file titles, ~512 repeating URLs, and unique URLs tagged
/// with `file_tag` and offset by `seed_offset`.
///
/// # Panics
///
/// Panics if the batch does not match `schema`.
pub fn shared_onpair_fixture_batch(
    schema: &SchemaRef,
    file_tag: &str,
    seed_offset: usize,
) -> RecordBatch {
    let shared_title_a =
        "Verification Report: Production Checkout Model Drift & Latency Analysis (Shard Alpha-01)";
    let shared_title_b =
        "Verification Report: Production Search Reranker Contract Assurance (Shard Beta-07)";
    let shared_short = "svc-ok";

    let rows_per_batch = 2_048;
    let mut titles: Vec<Option<String>> = Vec::with_capacity(rows_per_batch);
    let mut repeated_urls: Vec<Option<String>> = Vec::with_capacity(rows_per_batch);
    let mut unique_urls: Vec<Option<String>> = Vec::with_capacity(rows_per_batch);
    for i in 0..rows_per_batch {
        let title = match i % 128 {
            0 => Some(shared_title_a.to_owned()),
            1 => Some(shared_title_b.to_owned()),
            2 => Some(shared_short.to_owned()),
            3 => Some(String::new()),
            4 => None,
            k => Some(format!(
                "Verification Report: Service Cluster {:02} ({file_tag}) Daily Assurance Digest Entry #{k:04} (region=us-east-1, tier=prod)",
                k % 12
            )),
        };
        titles.push(title);

        // High-cardinality realistic URLs (~512 distinct across 4,096 rows per file,
        // ~8x repetition) that previously triggered DictStrategy probe false-aborts
        // when probe_compressor did not share OnPair's token table overhead.
        let url_bucket = i % 512;
        repeated_urls.push(Some(format!(
            "https://shop.wyrd-bench.example/catalog/category-{:02}/product-{url_bucket:04}/details?utm_source=organic&region=us-east-1&variant={:02}",
            url_bucket % 24,
            url_bucket % 8,
        )));

        let id = i + seed_offset;
        unique_urls.push(Some(format!(
            "https://analytics.wyrd.internal/v1/tenants/tenant-{:02}/runs/run-{:04}/spans/{file_tag}-span-{id:06}?region=us-east-1&env=prod",
            id % 16,
            id % 256,
        )));
    }
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(StringArray::from(titles)),
            Arc::new(StringArray::from(repeated_urls)),
            Arc::new(StringArray::from(unique_urls)),
        ],
    )
    .expect("shared onpair test batch")
}

/// Returns an `OnPair` array's dictionary bytes and offsets widened to `u64`,
/// the shared-parser fingerprint compared across files.
///
/// # Panics
///
/// Panics if the dictionary offsets cannot be executed or are not unsigned.
pub fn onpair_dict_table(arr: &vortex_onpair::OnPairArray) -> (Vec<u8>, Vec<u64>) {
    use vortex::array::VortexSessionExecute as _;
    use vortex_onpair::OnPairArraySlotsExt as _;

    let mut ctx = PROCESS.create_execution_ctx();
    let dict_bytes = arr.dict_bytes().as_slice().to_vec();
    let offsets_prim = arr
        .dict_offsets()
        .clone()
        .execute::<vortex::array::arrays::PrimitiveArray>(&mut ctx)
        .expect("execute dict offsets");
    let dict_offsets: Vec<u64> = match offsets_prim.ptype() {
        vortex::dtype::PType::U8 => offsets_prim
            .as_slice::<u8>()
            .iter()
            .map(|&v| u64::from(v))
            .collect(),
        vortex::dtype::PType::U16 => offsets_prim
            .as_slice::<u16>()
            .iter()
            .map(|&v| u64::from(v))
            .collect(),
        vortex::dtype::PType::U32 => offsets_prim
            .as_slice::<u32>()
            .iter()
            .map(|&v| u64::from(v))
            .collect(),
        vortex::dtype::PType::U64 => offsets_prim.as_slice::<u64>().to_vec(),
        other => panic!("unexpected dict_offsets ptype: {other:?}"),
    };
    (dict_bytes, dict_offsets)
}

/// Verifies that [`SharedOnPairParsers`] applies the shared `OnPair` parser
/// across multiple chunks and multiple output files for `Dict(OnPair)`
/// columns, prevents `DictStrategy` probe false-aborts on high-cardinality
/// realistic URL data, and embeds byte-identical `(dict_bytes, dict_offsets)`
/// token tables while keeping the `8 MiB` dictionary cap and lossless
/// round-trip decoding.
///
/// # Panics
///
/// Panics if writing, reopening, inspecting `Dict` layouts or `OnPair`
/// dictionary buffers, or round-trip decoding fails.
#[test]
fn shared_onpair_parsers_identical_fingerprint_and_no_dict_probe_abort() {
    assert_eq!(VORTEX_DICT_MAX_BYTES, 2 << 20);

    let tenant = DataTenantId::new_v7();
    let shared = Arc::new(SharedOnPairParsers::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("title", DataType::Utf8, true),
        Field::new("repeated_url", DataType::Utf8, true),
        Field::new("unique_url", DataType::Utf8, true),
    ]));

    let build_batch = |file_tag: &str, seed_offset: usize| {
        shared_onpair_fixture_batch(&schema, file_tag, seed_offset)
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let write_file = |name: &str, batches: &[RecordBatch]| -> std::path::PathBuf {
        let path = dir.path().join(name);
        let file = std::fs::File::create(&path).expect("create file");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            file,
            &schema,
            FIXTURE_OBJECT,
            VortexWriterOptions {
                compression_preset: Some(VortexCompressionPreset::Balanced),
                row_block_size: Some(2_048),
                parallel_encode: true,
                shared_onpair_parsers: Some(Arc::clone(&shared)),
                ..Default::default()
            },
        )
        .expect("open shared onpair writer");
        for batch in batches {
            writer.write(batch).expect("write batch");
        }
        writer.finish(tenant, None).expect("finish writer");
        path
    };

    let file_a_batches = vec![build_batch("file-a-0", 0), build_batch("file-a-1", 10_000)];
    let file_b_batches = vec![
        build_batch("file-b-0", 100_000),
        build_batch("file-b-1", 200_000),
    ];

    let path_a = write_file("shared_a.vortex", &file_a_batches);
    let path_b = write_file("shared_b.vortex", &file_b_batches);

    assert!(
        shared.get("title").is_some(),
        "Dict(OnPair) column 'title' must register a shared parser"
    );
    assert!(
        shared.get("repeated_url").is_some(),
        "Dict(OnPair) column 'repeated_url' must register a shared parser"
    );

    let run_a = SealedRun::open(&path_a, tenant).expect("open file A");
    let run_b = SealedRun::open(&path_b, tenant).expect("open file B");

    for col in ["title", "repeated_url"] {
        assert!(
            count_column_dict_layouts(&run_a.file, col) > 0
                && count_column_dict_layouts(&run_b.file, col) > 0,
            "DictStrategy must NOT abort Dict on '{col}' (a={}, b={})",
            count_column_dict_layouts(&run_a.file, col),
            count_column_dict_layouts(&run_b.file, col),
        );
    }

    for col in ["title", "repeated_url"] {
        let onpair_a = collect_column_onpair_arrays(&run_a, col);
        let onpair_b = collect_column_onpair_arrays(&run_b, col);
        assert!(
            !onpair_a.is_empty() && !onpair_b.is_empty(),
            "both files must emit Dict(OnPair) arrays for '{col}' (a={}, b={})",
            onpair_a.len(),
            onpair_b.len()
        );

        let expected_table = onpair_dict_table(&onpair_a[0]);
        for arr in onpair_a.iter().chain(onpair_b.iter()) {
            assert_eq!(
                onpair_dict_table(arr),
                expected_table,
                "every Dict(OnPair) chunk for '{col}' across files must share byte-identical (dict_bytes, dict_offsets)"
            );
        }
    }

    for (run, expected_batches) in [(run_a, &file_a_batches), (run_b, &file_b_batches)] {
        let expected =
            arrow::compute::concat_batches(&schema, expected_batches).expect("concat expected");
        let decoded: Vec<RecordBatch> = run
            .into_batches(None, 512)
            .expect("plan batches")
            .collect::<Result<Vec<_>, _>>()
            .expect("decode batches");
        let actual = arrow::compute::concat_batches(&schema, &decoded).expect("concat decoded");
        assert_eq!(actual.num_rows(), expected.num_rows());
        for col_idx in 0..expected.num_columns() {
            assert_eq!(
                actual.column(col_idx).as_ref(),
                expected.column(col_idx).as_ref(),
                "column {col_idx} must round-trip losslessly"
            );
        }
    }
}

/// Verifies that [`SharedOnPairParsers::train_from_batches`] stratifies
/// training bytes across all batches in a skewed multi-domain sequence so
/// later domains compress significantly smaller than training solely on
/// `batches[0]`.
///
/// # Panics
///
/// Panics if constructing batches, training parsers, or compressing with
/// `OnPair` fails.
#[test]
fn shared_onpair_parsers_train_from_batches_stratifies_across_batches() {
    use vortex::array::VortexSessionExecute as _;

    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let domain_templates = [
        "https://checkout-alpha.retail-west.example.com/api/v1/carts/session-token/items/sku",
        "https://search-bravo.discovery-eu.example.org/query/autocomplete/ranking/shard-north",
        "https://billing-charlie.finance-us.example.net/ledger/invoices/reconcile/period-q4",
        "https://media-delta.cdn-edge.example.io/assets/thumbnails/webp/resolution-1080p",
        "https://auth-echo.identity-core.example.dev/oauth2/authorize/callback/pkce-verifier",
        "https://metrics-foxtrot.observability.example.co/prometheus/remote-write/series-ingest",
        "https://dispatch-golf.logistics-hub.example.biz/shipments/manifest/warehouse-zone-9",
        "https://telemetry-hotel.collector-ap.example.app/v9/traces/spans/exporter-grpc-batch",
    ];

    // Each batch carries ~350 KiB of strings (> SHARED_ONPAIR_TRAINING_BYTES)
    // so single-batch training on batch 0 exhausts its 256 KiB budget
    // before ever seeing domain 7.
    let rows_per_batch = 3_500;
    let batches: Vec<RecordBatch> = domain_templates
        .iter()
        .enumerate()
        .map(|(domain_idx, prefix)| {
            let urls: Vec<Option<String>> = (0..rows_per_batch)
                .map(|row| {
                    Some(format!(
                        "{prefix}/bucket-{:02}/record-{row:05}?tenant=dom{domain_idx}&mode=prod",
                        row % 64
                    ))
                })
                .collect();
            RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(urls))])
                .expect("valid skewed URL batch")
        })
        .collect();

    let single_shared = SharedOnPairParsers::new();
    single_shared.train_from_batch(&batches[0]);
    let single_parser = single_shared
        .get("url")
        .expect("single-batch parser must be trained");

    let stratified_shared = SharedOnPairParsers::new();
    stratified_shared.train_from_batches(&batches);
    let stratified_parser = stratified_shared
        .get("url")
        .expect("stratified parser must be trained");

    // Build a VarBinViewArray from batch 7 and compare compressed sizes.
    let batch7_col = batches[7]
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("url column is Utf8");
    let vbv7 = VarBinViewArray::from_iter_nullable_str(batch7_col.iter());
    let mut ctx = PROCESS.create_execution_ctx();
    let single_compressed =
        vortex_onpair::onpair_compress_with_parser(&vbv7, &single_parser, &mut ctx)
            .expect("compress batch 7 with single-batch parser");
    let stratified_compressed =
        vortex_onpair::onpair_compress_with_parser(&vbv7, &stratified_parser, &mut ctx)
            .expect("compress batch 7 with stratified parser");

    let single_bytes = single_compressed.into_array().nbytes();
    let stratified_bytes = stratified_compressed.into_array().nbytes();
    assert!(
        stratified_bytes * 100 < single_bytes * 85,
        "stratified train_from_batches must compress batch 7 at least 15% smaller than train_from_batch(&batches[0]): stratified={stratified_bytes}B vs single={single_bytes}B"
    );
}

/// Converts `batch`'s first column, which must be `Utf8`, to a Vortex
/// `VarBinViewArray`.
///
/// # Panics
///
/// Panics if the first column is not a `StringArray`.
pub fn first_utf8_column_view(batch: &RecordBatch) -> VarBinViewArray {
    let column = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("url column is Utf8");
    VarBinViewArray::from_iter_nullable_str(column.iter())
}

/// Returns the encoded size of `vbv` compressed with the shared `parser`.
///
/// # Panics
///
/// Panics if `OnPair` compression fails.
pub fn onpair_nbytes(
    vbv: &VarBinViewArray,
    parser: &vortex_onpair::Parser,
    ctx: &mut vortex::array::ExecutionCtx,
) -> u64 {
    vortex_onpair::onpair_compress_with_parser(vbv, parser, ctx)
        .expect("compress with shared parser")
        .into_array()
        .nbytes()
}

/// Verifies that [`SharedOnPairParsers::train_from_batches`] handles both:
/// 1. An oversized (`300 KiB > SHARED_ONPAIR_TRAINING_BYTES`) leading
///    string in batch 0 without starving later batches.
/// 2. Severe within-batch skew (leading half domain A > 256 KiB, trailing
///    half domain B) by striding across rows within each batch.
///
/// # Panics
///
/// Panics if constructing batches, training parsers, or compressing with
/// `OnPair` fails.
#[test]
fn shared_onpair_parsers_train_from_batches_handles_within_batch_skew_and_oversized_leading_string()
{
    use vortex::array::VortexSessionExecute as _;

    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let mut ctx = PROCESS.create_execution_ctx();

    // 1. Oversized 300 KiB leading string in batch 0 must be clamped to
    // batch 0's quota so batch 7's URL domain is still sampled.
    let giant_urls: Vec<Option<String>> = vec![
        Some("Z".repeat(300 * 1024)),
        Some("https://legacy-blob.example.com/static".to_owned()),
    ];
    let batch0 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(StringArray::from(giant_urls))],
    )
    .expect("giant leading batch");

    let domain_templates = [
        "https://search-bravo.discovery-eu.example.org/query/autocomplete/ranking/shard-north",
        "https://billing-charlie.finance-us.example.net/ledger/invoices/reconcile/period-q4",
        "https://media-delta.cdn-edge.example.io/assets/thumbnails/webp/resolution-1080p",
        "https://auth-echo.identity-core.example.dev/oauth2/authorize/callback/pkce-verifier",
        "https://metrics-foxtrot.observability.example.co/prometheus/remote-write/series-ingest",
        "https://dispatch-golf.logistics-hub.example.biz/shipments/manifest/warehouse-zone-9",
        "https://telemetry-hotel.collector-ap.example.app/v9/traces/spans/exporter-grpc-batch",
    ];
    let mut batches = vec![batch0];
    for (idx, prefix) in domain_templates.iter().enumerate() {
        let urls: Vec<Option<String>> = (0..1_024)
            .map(|row| {
                Some(format!(
                    "{prefix}/bucket-{:02}/record-{row:05}?tenant=dom{idx}&mode=prod",
                    row % 32
                ))
            })
            .collect();
        batches.push(
            RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(urls))])
                .expect("domain batch"),
        );
    }

    let single_giant = SharedOnPairParsers::new();
    single_giant.train_from_batch(&batches[0]);
    let single_giant_parser = single_giant.get("url").expect("single giant parser");

    let stratified_giant = SharedOnPairParsers::new();
    stratified_giant.train_from_batches(&batches);
    let stratified_giant_parser = stratified_giant
        .get("url")
        .expect("stratified giant parser");

    let vbv7 = first_utf8_column_view(&batches[7]);
    let single_giant_bytes = onpair_nbytes(&vbv7, &single_giant_parser, &mut ctx);
    let stratified_giant_bytes = onpair_nbytes(&vbv7, &stratified_giant_parser, &mut ctx);
    assert!(
        stratified_giant_bytes * 100 < single_giant_bytes * 75,
        "300 KiB leading string must not starve batch 7: stratified={stratified_giant_bytes}B vs single={single_giant_bytes}B"
    );

    // 2. Within-batch skew: 4,096 rows (~400 KiB) of domain A followed by
    // 4,096 rows (~400 KiB) of domain B in one batch. Strided sampling
    // must see domain B and beat prefix-only training on the tail half.
    let half = 4_096;
    let mut skewed_urls: Vec<Option<String>> = Vec::with_capacity(half * 2);
    for row in 0..half {
        skewed_urls.push(Some(format!(
            "https://checkout-alpha.retail-west.example.com/api/v1/carts/session-token/item-{row:05}?zone=usw2"
        )));
    }
    for row in 0..half {
        skewed_urls.push(Some(format!(
            "https://telemetry-hotel.collector-ap.example.app/v9/traces/spans/exporter-grpc/span-{row:05}?region=apse2"
        )));
    }
    let skewed_batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(StringArray::from(skewed_urls))],
    )
    .expect("skewed batch");
    let prefix_only_batch = skewed_batch.slice(0, half);
    let tail_batch = skewed_batch.slice(half, half);

    let prefix_only = SharedOnPairParsers::new();
    prefix_only.train_from_batch(&prefix_only_batch);
    let prefix_parser = prefix_only.get("url").expect("prefix parser");

    let strided_single = SharedOnPairParsers::new();
    strided_single.train_from_batches(std::slice::from_ref(&skewed_batch));
    let strided_parser = strided_single.get("url").expect("strided parser");

    let tail_vbv = first_utf8_column_view(&tail_batch);
    let prefix_tail_bytes = onpair_nbytes(&tail_vbv, &prefix_parser, &mut ctx);
    let strided_tail_bytes = onpair_nbytes(&tail_vbv, &strided_parser, &mut ctx);
    assert!(
        strided_tail_bytes * 100 < prefix_tail_bytes * 85,
        "strided within-batch sampling must compress tail half >=15% smaller than prefix-only: strided={strided_tail_bytes}B vs prefix={prefix_tail_bytes}B"
    );
}

#[test]
fn shared_encode_worker_count_honors_effective_cpu_without_arbitrary_cap() {
    // Explicit effective_cpu takes precedence over env vars and host
    // parallelism without any arbitrary upper cap.
    assert_eq!(
        resolve_encode_worker_count_from(Some(16), Some("8"), Some("4"), 32),
        16
    );
    assert_eq!(
        resolve_encode_worker_count_from(Some(32), Some("16"), Some("16"), 32),
        32
    );
    assert_eq!(
        resolve_encode_worker_count_from(Some(64), None, None, 32),
        64
    );
    assert_eq!(
        resolve_encode_worker_count_from(Some(128), None, None, 32),
        128
    );
    assert_eq!(
        resolve_encode_worker_count_from(Some(0), Some("16"), Some("16"), 32),
        1
    );

    // When explicit is None, falls back to WYRD_BIFROST_EFFECTIVE_CPU,
    // then WYRD_CPU_LIMIT, then available_parallelism.
    assert_eq!(
        resolve_encode_worker_count_from(None, Some("16"), Some("32"), 64),
        16
    );
    assert_eq!(
        resolve_encode_worker_count_from(None, None, Some("16"), 32),
        16
    );
    assert_eq!(
        resolve_encode_worker_count_from(None, Some("0"), Some("24"), 32),
        24
    );
    assert_eq!(
        resolve_encode_worker_count_from(None, Some("invalid"), Some("48"), 32),
        48
    );
    assert_eq!(resolve_encode_worker_count_from(None, None, None, 32), 32);
    assert_eq!(resolve_encode_worker_count_from(None, None, None, 0), 1);

    // Real VortexEncodeRuntime worker pools match requested effective_cpu
    // counts exactly, including counts above typical host core counts.
    for (requested, expected) in [(0, 1), (1, 1), (4, 4), (16, 16), (32, 32), (48, 48)] {
        let rt = VortexEncodeRuntime::new(requested);
        assert_eq!(
            rt.worker_count(),
            expected,
            "VortexEncodeRuntime::new({requested}) must spawn {expected} workers"
        );
    }

    // Opening BifrostVortexWriter with explicit encode_workers writes and
    // seals cleanly on the effective_cpu-sized shared encode pool.
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1_i64, 2, 3, 4])),
            Arc::new(StringArray::from(vec!["alpha", "beta", "gamma", "delta"])),
        ],
    )
    .expect("batch");
    for workers in [4_usize, 16] {
        let mut writer = BifrostVortexWriter::try_new_with_options_and_encode_workers(
            Vec::new(),
            &schema,
            "tenant/table/encode-pool.vortex",
            VortexWriterOptions {
                parallel_encode: true,
                ..Default::default()
            },
            workers,
        )
        .expect("open writer with explicit encode workers");
        writer.write(&batch).expect("write batch");
        let (summary, seal, bytes) = writer
            .finish(DataTenantId::new_v7(), None)
            .expect("finish writer");
        assert_eq!(summary.row_count(), 4);
        assert!(!bytes.is_empty());
        seal.verify("tenant/table/encode-pool.vortex", &schema)
            .expect("seal verifies");
    }
}

/// The ranged reads and `HEAD` requests a logged store served, in order.
#[derive(Debug, Default)]
pub struct ReadLog {
    ranges: Mutex<Vec<object_store::GetRange>>,
    heads: std::sync::atomic::AtomicUsize,
    /// While set, every ranged read parks until [`Self::release_reads`].
    held: std::sync::atomic::AtomicBool,
    /// Ranged reads parked on `held` right now; a dropped read unparks.
    parked: std::sync::atomic::AtomicUsize,
    /// Wakes parked reads on release.
    released: tokio::sync::Notify,
    /// Wakes [`Self::read_parked`] whenever a read parks.
    parked_changed: tokio::sync::Notify,
}

impl ReadLog {
    /// The byte ranges read so far from an object of `len` bytes.
    ///
    /// # Panics
    /// Panics when a logged range does not fit the object.
    pub fn ranges(&self, len: u64) -> Vec<Range<u64>> {
        self.ranges
            .lock()
            .expect("read log")
            .iter()
            .map(|range| range.as_range(len).expect("a logged range fits"))
            .collect()
    }

    /// Number of `HEAD` requests served so far.
    pub fn head_count(&self) -> usize {
        self.heads.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Parks every later ranged read until [`Self::release_reads`].
    pub fn hold_reads(&self) {
        self.held.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Releases every parked and later ranged read.
    pub fn release_reads(&self) {
        self.held.store(false, std::sync::atomic::Ordering::SeqCst);
        self.released.notify_waiters();
    }

    /// Ranged reads parked right now.
    pub fn parked_reads(&self) -> usize {
        self.parked.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Resolves once at least one ranged read is parked.
    pub async fn read_parked(&self) {
        loop {
            let changed = self.parked_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.parked_reads() > 0 {
                return;
            }
            changed.await;
        }
    }

    /// Parks the calling read while reads are held, counting it in `parked`
    /// until it is released or dropped.
    pub async fn gate(&self) {
        /// Uncounts a parked read however it ends.
        struct Parked<'a>(&'a std::sync::atomic::AtomicUsize);
        impl Drop for Parked<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        if !self.held.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.parked
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _parked = Parked(&self.parked);
        self.parked_changed.notify_waiters();
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if !self.held.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            released.await;
        }
    }

    /// Logs `range`.
    ///
    /// # Panics
    ///
    /// Panics if the read log lock is poisoned.
    pub fn push(&self, range: object_store::GetRange) {
        self.ranges.lock().expect("read log").push(range);
    }

    /// Logs one `HEAD` request.
    pub fn push_head(&self) {
        self.heads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A store that logs every ranged read before delegating it.
#[derive(Debug)]
pub struct LoggedStore {
    /// The store every call delegates to.
    pub inner: Arc<dyn ObjectStore>,
    /// Where ranged reads are logged.
    pub log: Arc<ReadLog>,
}

impl fmt::Display for LoggedStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LoggedStore({})", self.inner)
    }
}

#[async_trait]
impl ObjectStore for LoggedStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        if options.head {
            self.log.push_head();
        }
        if let Some(range) = &options.range {
            self.log.push(range.clone());
            self.log.gate().await;
        }
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        for range in ranges {
            self.log.push(range.clone().into());
        }
        self.log.gate().await;
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }

    async fn rename_opts(
        &self,
        from: &Path,
        to: &Path,
        options: RenameOptions,
    ) -> object_store::Result<()> {
        self.inner.rename_opts(from, to, options).await
    }
}

/// The byte ranges of every segment under the layout at `path` in
/// `bytes`'s footer, each name a child of the layout before it, past
/// any wrapping layout.
///
/// # Panics
/// Panics when a name is not a child on the path.
pub fn segment_ranges(bytes: &Bytes, path: &[&str]) -> Vec<Range<u64>> {
    let file = open(bytes.to_vec());
    let mut node: LayoutRef = Arc::clone(file.footer().layout());
    for name in path {
        let parent = node;
        node = parent
            .depth_first_traversal()
            .map(|layout| layout.expect("layout"))
            .find_map(|layout| {
                layout
                    .child_names()
                    .zip(layout.children().expect("children"))
                    .find_map(|(child, layout)| (child.as_ref() == *name).then_some(layout))
            })
            .unwrap_or_else(|| panic!("no child {name} on {path:?}"));
    }
    let segments = file.footer().segment_map();
    node.depth_first_traversal()
        .flat_map(|layout| layout.expect("layout").segment_ids())
        .map(|id| {
            let spec = &segments[*id as usize];
            spec.offset..spec.offset + u64::from(spec.length)
        })
        .collect()
}

/// Whether any of `reads` overlaps any of `segments`.
pub fn overlaps(reads: &[Range<u64>], segments: &[Range<u64>]) -> bool {
    reads.iter().any(|read| {
        segments
            .iter()
            .any(|segment| read.start < segment.end && segment.start < read.end)
    })
}

/// The bytes an open reads before it knows the file's layout: the
/// footer read covers at most this many bytes at the object's tail.
pub const FOOTER_WINDOW: u64 = 1 << 16;

/// The ranges of the segments under `path` in `file` that lie wholly
/// before its footer window, so only a payload read can fetch them.
pub fn payload_ranges(file: &Bytes, path: &[&str]) -> Vec<Range<u64>> {
    let window = file.len() as u64 - FOOTER_WINDOW;
    segment_ranges(file, path)
        .into_iter()
        .filter(|range| range.end <= window)
        .collect()
}
