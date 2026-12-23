use super::*;
use crate::scribe::geometry::DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES;

/// Plans a frozen-generation encode at the default staging target with no
/// member facts, the shape every encoder test writes under.
fn staged_plan<'a>(
    tenant: DataTenantId,
    scratch_dir: &'a Path,
    object_base: &'a str,
    layout: &'a PhysicalLayout,
) -> ArtifactPlan<'a> {
    ArtifactPlan {
        destination: ArtifactDestination::Local(scratch_dir),
        object_base,
        layout,
        first_ordinal: 0,
        target_object_bytes: DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES,
        tenant,
        table_version: TableVersion::INITIAL,
        partition: &STAGED_PARTITION,
        member_facts: None,
    }
}

/// The physical partition every encoder test plans under.
static STAGED_PARTITION: std::sync::LazyLock<crate::catalog::PhysicalPartition> =
    std::sync::LazyLock::new(|| {
        crate::catalog::PhysicalPartition::time_only(crate::test_support::day_partition(
            2026, 7, 14,
        ))
    });

/// Opens a sealed local artifact as the tenant its own seal names.
///
/// # Panics
/// Panics when the artifact cannot be opened or its seal is invalid.
fn sealed(path: &Path) -> crate::vortex::SealedRun {
    crate::vortex::SealedRun::open_recovered(path).expect("sealed artifact")
}

/// Decodes every row of a sealed local artifact in its logical schema.
///
/// # Panics
/// Panics when the artifact cannot be opened or decoded.
fn read_sealed(path: &Path) -> Vec<RecordBatch> {
    sealed(path)
        .into_batches(None, 8192)
        .expect("sealed scan")
        .collect::<Result<_, _>>()
        .expect("sealed batches")
}

use arrow::array::AsArray;
use arrow::array::{NullArray, RecordBatch, StringArray, TimestampMicrosecondArray};
use arrow::compute::concat_batches;
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};

use std::sync::Arc;
use wyrd_spec::ids::DataTenantId;

use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::scribe::seal_key::{SealKey, TimePartition};

/// A scratch artifact syncs and resets its backlog once it crosses the
/// sync interval, and keeps counting below it. Inside laned work, writes
/// below the interval keep the encoder's CPU lane and the sync returns
/// it to other work.
///
/// # Panics
/// Panics when the scratch file cannot be written, the backlog is not
/// reset at the interval, or the lane is held across the sync.
#[test]
fn syncing_file_resets_backlog_at_interval() {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use wyrd_runtime::resources::{ProcessResources, Workload};

    let scratch = tempfile::tempdir().expect("syncing scratch");
    let file = std::fs::File::create(scratch.path().join("artifact.parquet"))
        .expect("scratch artifact");
    let mut syncing = SyncingFile::new(file);
    let resources = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
    let workloads = resources.workloads();
    let operation = workloads.begin(Workload::Bifrost, None, None);
    let lanes = workloads.lanes();
    let mut poll = pin!(lanes.laned(operation.context(), async {
        let chunk = vec![0_u8; 1024 * 1024];
        for _ in 0..7 {
            syncing.write_all(&chunk).expect("write below interval");
        }
        assert_eq!(syncing.unsynced, 7 * 1024 * 1024);
        let encoding = lanes.free();
        syncing.write_all(&chunk).expect("write to interval");
        assert_eq!(syncing.unsynced, 0);
        let synced = lanes.free();
        syncing.write_all(&[1]).expect("write past interval");
        assert_eq!(syncing.unsynced, 1);
        (encoding, synced)
    }));
    let Poll::Ready((encoding, synced)) =
        poll.as_mut().poll(&mut Context::from_waker(Waker::noop()))
    else {
        panic!("the poll completes");
    };
    assert_eq!(encoding, 0, "unsynced writes keep the only lane");
    assert_eq!(synced, 1, "the sync returned the lane");
    assert_eq!(lanes.free(), 1, "the lane is returned exactly once");
}

/// Builds one metadata-light stored batch with the requested row count.
fn candidate_batch(rows: usize) -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("value", DataType::Null, true)])),
        vec![Arc::new(NullArray::new(rows))],
    )
    .expect("candidate fixture")
}

/// Asserts one candidate list exactly partitions its batches within bounds.
///
/// Each candidate must be non-empty, its row count must equal the sum of the
/// batches it spans — so grouping can neither lose nor double-count rows —
/// and it must stay under the target row ceiling unless it is a single
/// oversized batch, which has no smaller legal grouping.
///
/// # Panics
///
/// Panics if any candidate is empty, miscounts its rows, or exceeds the
/// target without being a lone oversized batch.
fn assert_candidates_cover_batches_within_bounds(
    batches: &[RecordBatch],
    candidates: &[FileCandidate],
) {
    for candidate in candidates {
        assert!(candidate.start < candidate.end);
        assert_eq!(
            candidate.rows,
            batches[candidate.start..candidate.end]
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>()
        );
        assert!(
            candidate.rows <= FILE_CANDIDATE_TARGET_ROWS
                || candidate.end - candidate.start == 1
        );
    }
}

/// Whole stored batches close before exceeding the row target independently
/// for each seal key, while an oversized first batch remains whole.
#[test]
fn whole_batch_file_candidates_preserve_writer_bounds() {
    let first = (
        SealKey::new(
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Bifrost, "candidate-first"),
            crate::test_support::day_partition(2026, 7, 14),
        ),
        vec![
            candidate_batch(60 * 1024),
            candidate_batch(40 * 1024),
            candidate_batch(1),
            candidate_batch(120 * 1024),
            candidate_batch(2),
        ],
    );
    let second = (
        SealKey::new(
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Bifrost, "candidate-second"),
            crate::test_support::day_partition(2026, 7, 15),
        ),
        vec![
            candidate_batch(100 * 1024 - 1),
            candidate_batch(1),
            candidate_batch(120 * 1024),
        ],
    );
    assert_ne!(first.0, second.0);

    let first_candidates = file_candidates(&first.1);
    assert_eq!(
        first_candidates,
        vec![
            FileCandidate {
                start: 0,
                end: 2,
                rows: 100 * 1024,
            },
            FileCandidate {
                start: 2,
                end: 3,
                rows: 1,
            },
            FileCandidate {
                start: 3,
                end: 4,
                rows: 120 * 1024,
            },
            FileCandidate {
                start: 4,
                end: 5,
                rows: 2,
            },
        ]
    );
    let second_candidates = file_candidates(&second.1);
    assert_eq!(
        second_candidates,
        vec![
            FileCandidate {
                start: 0,
                end: 2,
                rows: 100 * 1024,
            },
            FileCandidate {
                start: 2,
                end: 3,
                rows: 120 * 1024,
            },
        ]
    );
    assert_eq!(first_candidates[0].start, 0);
    assert_eq!(second_candidates[0].start, 0);
    assert_eq!(first_candidates[2].rows, 120 * 1024);
    assert_eq!(second_candidates[1].rows, 120 * 1024);
    assert_candidates_cover_batches_within_bounds(&first.1, &first_candidates);
    assert_candidates_cover_batches_within_bounds(&second.1, &second_candidates);
}

fn build_test_frozen(
    seal_partition: TimePartition,
    seal_tenant: DataTenantId,
    services: Vec<&str>,
    timestamps: Vec<i64>,
) -> FrozenMemtable {
    let schema = Arc::new(Schema::new(vec![
        with_field_id(Field::new("service", DataType::Utf8, false), 1),
        with_field_id(
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
            2,
        ),
    ]));

    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(StringArray::from(services)),
            Arc::new(TimestampMicrosecondArray::from(timestamps).with_timezone("+00:00")),
        ],
    )
    .unwrap();
    frozen_from_batch(seal_partition, seal_tenant, batch)
}

/// `field` carrying Iceberg field ID `id`, as every registered table's
/// physical schema does.
fn with_field_id(field: Field, id: i32) -> Field {
    field.with_metadata(std::collections::HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        id.to_string(),
    )]))
}

/// Freezes one batch of the `bifrost.events` fixture table.
fn frozen_from_batch(
    seal_partition: TimePartition,
    seal_tenant: DataTenantId,
    batch: RecordBatch,
) -> FrozenMemtable {
    let seal_key = SealKey::new(
        seal_tenant,
        TableRef::new(BifrostNamespace::Bifrost, "events"),
        seal_partition,
    );

    FrozenMemtable {
        seal_id: 0,
        seal_key,
        shard_id: 0,
        schema: batch.schema(),
        batches: vec![batch].into(),
        statistics: Arc::default(),
        metas: vec![],
        opened_at: std::time::Instant::now(),
        closed_at: std::time::Instant::now(),
        arrow_bytes: 0,
        charge: Arc::default(),
        usage: None,
        oldest_usage_at_micros: None,
    }
}

/// Encodes through a real scratch directory and retains it for assertions.
fn encode_for_test(
    frozen: &FrozenMemtable,
    binding: &TenantTableBinding,
    tenant: DataTenantId,
) -> (tempfile::TempDir, ParquetEncoded) {
    let scratch = tempfile::tempdir().expect("test scratch");
    let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
    let encoded = encode_batch(
        frozen,
        binding,
        staged_plan(
            tenant,
            scratch.path(),
            "s3://bucket/table/day=2026-07-14/scribe-test-0",
            &layout,
        ),
        crate::resources::ScribeResources::for_test(),
    )
    .expect("Scribe Parquet encode");
    (scratch, encoded)
}

/// Builds one whole stored batch retained as one candidate input boundary.
fn whole_member_batch(first_timestamp: i64, rows: usize) -> RecordBatch {
    let row_count = i64::try_from(rows).expect("test row count fits i64");
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        )])),
        vec![Arc::new(
            TimestampMicrosecondArray::from_iter_values(
                first_timestamp..first_timestamp + row_count,
            )
            .with_timezone("+00:00"),
        )],
    )
    .expect("whole member batch")
}

/// Proves forced selective seal publishes multiple candidates as one
/// contiguous deterministic artifact set.
#[test]
fn forced_seal_multi_candidate_member_has_one_deterministic_artifact_set() {
    let tenant = DataTenantId::new_v7();
    let day = crate::test_support::day_partition(2026, 7, 14);
    let schema = Arc::new(Schema::new(vec![Field::new(
        "event_time",
        DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
        false,
    )]));
    let frozen = FrozenMemtable {
        seal_id: 41,
        seal_key: SealKey::new(
            tenant,
            TableRef::new(BifrostNamespace::Bifrost, "forced_member"),
            day,
        ),
        shard_id: 3,
        schema,
        batches: vec![
            whole_member_batch(0, 60 * 1024),
            whole_member_batch(60 * 1024, 50 * 1024),
        ]
        .into(),
        statistics: Arc::default(),
        metas: vec![],
        opened_at: std::time::Instant::now(),
        closed_at: std::time::Instant::now(),
        arrow_bytes: 0,
        charge: Arc::default(),
        usage: None,
        oldest_usage_at_micros: None,
    };
    let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
        .expect("tenant binding");
    let (_scratch, encoded) = encode_for_test(&frozen, &binding, tenant);
    let facts = encoded
        .artifacts
        .iter()
        .map(|artifact| (artifact.ordinal, artifact.row_count))
        .collect::<Vec<_>>();
    assert_eq!(facts, vec![(0, 60 * 1024), (1, 50 * 1024)]);
}

/// Number of high-cardinality payload columns in the low-compressibility
/// fixture, chosen so one batch encodes to many MiB.
const INCOMPRESSIBLE_PAYLOAD_COLUMNS: usize = 48;

/// Builds one deterministic low-compressibility frozen member.
///
/// Every payload column holds distinct pseudo-random 32-bit values, so the
/// dictionary the writer recipe enables never collapses: the encoder writes
/// both a dictionary page and its index stream, and ZSTD cannot recover
/// either, so the encoded size tracks the row count.
fn incompressible_frozen(tenant: DataTenantId, rows: usize) -> FrozenMemtable {
    let mut fields = vec![Field::new(
        "event_time",
        DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
        false,
    )];
    let row_count = i64::try_from(rows).expect("test row count fits i64");
    let mut columns: Vec<arrow::array::ArrayRef> = vec![Arc::new(
        TimestampMicrosecondArray::from_iter_values(0..row_count).with_timezone("+00:00"),
    )];
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for column in 0..INCOMPRESSIBLE_PAYLOAD_COLUMNS {
        fields.push(Field::new(
            format!("payload_{column:02}"),
            DataType::Int32,
            false,
        ));
        let values = (0..rows)
            .map(|_| {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut mixed = state;
                mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                let bytes = (mixed ^ (mixed >> 31)).to_le_bytes();
                i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
            })
            .collect::<Vec<_>>();
        columns.push(Arc::new(arrow::array::Int32Array::from(values)));
    }
    let schema = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(Arc::clone(&schema), columns)
        .expect("low-compressibility fixture batch");
    FrozenMemtable {
        seal_id: 7,
        seal_key: SealKey::new(
            tenant,
            TableRef::new(BifrostNamespace::Bifrost, "incompressible"),
            crate::test_support::day_partition(2026, 7, 14),
        ),
        shard_id: 1,
        schema,
        batches: vec![batch].into(),
        statistics: Arc::default(),
        metas: vec![],
        opened_at: std::time::Instant::now(),
        closed_at: std::time::Instant::now(),
        arrow_bytes: 0,
        charge: Arc::default(),
        usage: None,
        oldest_usage_at_micros: None,
    }
}

/// Encodes one frozen member through the rolling writer at an exact target.
fn encode_with_target(
    frozen: &FrozenMemtable,
    binding: &TenantTableBinding,
    tenant: DataTenantId,
    scratch_dir: &Path,
    target_object_bytes: u64,
) -> Result<ParquetEncoded, ScribeError> {
    let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
    encode_batch(
        frozen,
        binding,
        ArtifactPlan {
            target_object_bytes,
            ..staged_plan(tenant, scratch_dir, "tenant/table/incompressible", &layout)
        },
        crate::resources::ScribeResources::for_test(),
    )
}

/// A batch whose encoding passes the object target is written whole into
/// one artifact, never refused, split, or re-encoded, and a retry
/// reproduces it byte for byte.
///
/// Rolling is decided only after a batch is written, so a target far below
/// one batch's encoded size is a soft overshoot, not a failure.
///
/// # Panics
///
/// Panics when the batch is refused, split across artifacts, fails to
/// overshoot the target, loses statistics, or encodes differently on retry.
#[test]
fn a_batch_encoding_past_the_object_target_is_one_deterministic_artifact() {
    let tenant = DataTenantId::new_v7();
    let rows = 150_000;
    let target = 1024 * 1024;
    let frozen = incompressible_frozen(tenant, rows);
    let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
        .expect("tenant binding");
    let scratch = tempfile::tempdir().expect("rolling scratch");
    let encoded = encode_with_target(&frozen, &binding, tenant, scratch.path(), target)
        .expect("an encoding past the target is accepted");

    let facts = encoded
        .artifacts
        .iter()
        .map(|artifact| (artifact.ordinal, artifact.row_count))
        .collect::<Vec<_>>();
    assert_eq!(facts, vec![(0, rows)], "one batch is one artifact");
    let artifact = &encoded.artifacts[0];
    assert!(
        artifact.file_size > target,
        "the fixture must overshoot the target, observed {} bytes",
        artifact.file_size
    );
    assert_eq!(
        artifact.row_group_stats.len(),
        1,
        "a Vortex object reports one statistic for the whole object"
    );
    assert!(
        artifact
            .row_group_stats
            .iter()
            .all(|stats| stats.min_event_time.is_some() && stats.max_event_time.is_some()),
        "statistics must survive every group"
    );

    let mut sealed = std::fs::read_dir(scratch.path())
        .expect("scratch listing")
        .map(|entry| entry.expect("scratch entry").file_name())
        .collect::<Vec<_>>();
    sealed.sort_unstable();
    assert_eq!(
        sealed.len(),
        1,
        "no artifact may be deleted or re-encoded: {sealed:?}"
    );

    let retry_scratch = tempfile::tempdir().expect("retry scratch");
    let retried = encode_with_target(&frozen, &binding, tenant, retry_scratch.path(), target)
        .expect("deterministic retry is accepted");
    let identity = |encoded: &ParquetEncoded| {
        encoded
            .artifacts
            .iter()
            .map(|artifact| {
                (
                    artifact.object_identity.clone(),
                    artifact.file_size,
                    artifact.checksum.clone(),
                    artifact.row_count,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        identity(&retried),
        identity(&encoded),
        "retry must reproduce identical artifacts byte for byte"
    );
}

/// Asserts the statistic the writer reported is the footer's own: one for
/// the whole object, with event-time bounds preserved and ordered.
///
/// A claim prunes on these bounds without reopening the data pages, so a
/// reported statistic that does not correspond to a flushed row group, or
/// that lost its event-time bounds, would silently break pruning.
///
/// # Panics
///
/// Panics when the counts disagree, a group's row count differs from the
/// reported one, or an event-time bound is absent or misordered.
fn assert_row_group_stats_match_footer(
    footer: &vortex::file::Footer,
    artifact: &BoundedParquetArtifact,
) {
    assert_eq!(
        artifact.row_group_stats.len(),
        1,
        "one reported statistic per sealed object"
    );
    for stats in &artifact.row_group_stats {
        assert_eq!(
            footer.row_count(),
            u64::try_from(stats.row_count).expect("row count fits u64")
        );
        assert!(
            stats.min_event_time.is_some() && stats.max_event_time.is_some(),
            "event-time bounds must survive into the claim's evidence"
        );
        assert!(
            stats.min_event_time <= stats.max_event_time,
            "event-time bounds must be ordered"
        );
    }
}

/// Asserts one sealed artifact's seal describes the artifact that carries
/// it: its own object identity, the authenticated tenant, and the exact
/// fingerprint of the schema it was sealed with.
///
/// A claim reads seals of files it did not write, so the fingerprint and
/// object identity must be the artifact's own rather than a sibling's.
///
/// # Panics
///
/// Panics when the seal names another artifact, tenant or schema.
fn assert_footer_identity_names_this_artifact(
    seal: &crate::vortex::VortexSeal,
    artifact: &BoundedParquetArtifact,
    sealed_fingerprint: &str,
    tenant: DataTenantId,
) {
    let identity = seal.identity();
    assert_eq!(
        identity.schema_fingerprint, sealed_fingerprint,
        "the seal fingerprint is the exact layout the writer sealed"
    );
    assert_eq!(
        identity.object_identity, artifact.object_identity,
        "each artifact names itself, never its sibling"
    );
    assert_eq!(
        identity.tenant,
        tenant.to_string(),
        "the seal records the authenticated seal tenant"
    );
}

/// AC22/AC3 unit owner: every sealed artifact's footer carries the complete
/// evidence a later claim needs, per artifact, across a rolled object.
///
/// A claim reads objects it did not write. Everything it must decide —
/// which schema it holds, which committed object it is, and where its row
/// groups and their event-time bounds are — has to be readable from that
/// file's own footer. This owner encodes a member that rolls into two
/// artifacts and proves each footer stands alone: identities are per
/// artifact and never shared, the identity fields are exact, the returned
/// row-group statistics
/// are the footer's own, and the physical size, checksum and row count
/// agree with the bytes on disk.
///
/// # Panics
///
/// Panics when an artifact's footer is missing a field, carries another
/// artifact's identity, disagrees with the writer's reported statistics or
/// fingerprint, or does not decode to the rows the artifact claims.
#[test]
fn sealed_artifacts_preserve_complete_claim_evidence() {
    let tenant = DataTenantId::new_v7();
    let mut frozen = incompressible_frozen(tenant, FILE_CANDIDATE_TARGET_ROWS + 16);
    let whole = frozen.batches[0].clone();
    frozen.batches = vec![
        whole.slice(0, FILE_CANDIDATE_TARGET_ROWS),
        whole.slice(FILE_CANDIDATE_TARGET_ROWS, 16),
    ]
    .into();
    let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
        .expect("tenant binding");
    let scratch = tempfile::tempdir().expect("rolling scratch");
    let encoded = encode_with_target(
        &frozen,
        &binding,
        tenant,
        scratch.path(),
        DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES,
    )
    .expect("the rolling writer seals the member");
    assert_eq!(
        encoded.artifacts.len(),
        2,
        "the fixture must roll so per-artifact footer evidence is proven, not shared"
    );

    let mut identities = Vec::new();
    for (offset, artifact) in encoded.artifacts.iter().enumerate() {
        assert_eq!(
            usize::from(artifact.ordinal),
            offset,
            "artifact ordinals are contiguous from zero"
        );
        identities.push(artifact.object_identity.clone());

        let run = sealed(artifact.local_file().expect("local artifact"));

        assert_footer_identity_names_this_artifact(
            run.seal(),
            artifact,
            &hex::encode(crate::parquet::footer::schema_fingerprint(frozen.schema.as_ref()).0),
            tenant,
        );

        assert_row_group_stats_match_footer(run.footer(), artifact);

        // The physical facts agree with the bytes on disk.
        let on_disk = std::fs::metadata(artifact.local_file().expect("local artifact"))
            .expect("sealed artifact stat");
        assert_eq!(artifact.file_size, on_disk.len());
        assert_eq!(
            artifact.checksum,
            checksum_file(artifact.local_file().expect("local artifact")).expect("checksum")
        );
        let decoded: usize = read_sealed(artifact.local_file().expect("local artifact"))
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert_eq!(
            decoded, artifact.row_count,
            "the artifact decodes to exactly the rows it claims"
        );

        assert_promotion_record_describes_this_artifact(artifact, on_disk.len());
    }

    identities.sort_unstable();
    identities.dedup();
    assert_eq!(
        identities.len(),
        encoded.artifacts.len(),
        "object identities are unique across the rolled claim"
    );
}

/// Asserts one artifact's promotion record describes that artifact's bytes.
///
/// The promotion record is the evidence a later claim and the catalog
/// promoter actually consume, so it is part of the footer contract rather
/// than a by-product: it must describe *this* artifact's own bytes, carry
/// no split offsets (a Vortex object has no row groups), and hold bounds
/// that rebuild losslessly. A record derived from a sibling's size or a
/// stale row count would promote an object the table cannot read.
///
/// # Panics
///
/// Panics when the record contradicts the artifact's row count or on-disk
/// size, carries split offsets, has empty or disagreeing statistics, or
/// its wire form is not byte-stable across a round trip.
fn assert_promotion_record_describes_this_artifact(
    artifact: &BoundedParquetArtifact,
    on_disk_len: u64,
) {
    let metrics = &artifact.data_file_metrics;
    assert_eq!(
        metrics.record_count,
        u64::try_from(artifact.row_count).expect("row count fits u64"),
        "the promotion record counts this artifact's own rows"
    );
    assert_eq!(
        metrics.file_size_in_bytes, on_disk_len,
        "the promotion record states the bytes actually on disk"
    );
    assert_eq!(
        metrics.split_offsets, None,
        "a Vortex object has no row groups to offset"
    );
    assert!(
        !metrics.column_sizes.is_empty() && !metrics.value_counts.is_empty(),
        "per-column footer statistics must survive into the record"
    );
    for (field, count) in &metrics.value_counts {
        assert_eq!(
            *count, metrics.record_count,
            "field {field} must count every row of the artifact"
        );
    }
    assert_eq!(
        metrics.lower_bounds.keys().collect::<Vec<_>>(),
        metrics.upper_bounds.keys().collect::<Vec<_>>(),
        "a bounded column carries both of its bounds"
    );
    assert!(
        !metrics.lower_bounds.is_empty(),
        "an artifact with rows has at least one bounded column"
    );
    // The record travels to publication, S6 and Forge as bytes, so a
    // projection that only holds together in this process proves
    // nothing. Round-tripping it here is the writer's half of that
    // handoff: the wire form must be lossless and, because every map is
    // ordered, byte-identical for the same footer on every replay.
    let wire = serde_json::to_vec(metrics).expect("the promotion record serializes");
    let returned: crate::vortex::promotion::ScribeDataFileV1 =
        serde_json::from_slice(&wire).expect("the promotion record deserializes");
    assert_eq!(
        &returned, metrics,
        "the promotion record's wire form must be lossless"
    );
    assert_eq!(
        serde_json::to_vec(&returned).expect("the returned record serializes"),
        wire,
        "the same footer must encode to the same bytes on every replay"
    );
}

/// Reads one encoded artifact and proves its seal tenant and timestamp
/// order.
///
/// # Panics
///
/// Panics when the artifact cannot be decoded, its footer does not record
/// `tenant`, or its event times differ from `expected_times`.
fn assert_encoded_rows(encoded: &ParquetEncoded, tenant: DataTenantId, expected_times: &[i64]) {
    let batch = crate::vortex::SealedRun::open(
        encoded.artifacts[0].local_file().expect("local artifact"),
        tenant,
    )
    .expect("the seal records the seal tenant")
    .into_batches(None, 8192)
    .expect("encoded scan")
    .next()
    .expect("encoded batch")
    .expect("decoded batch");
    let times = batch
        .column_by_name("event_time")
        .expect("event time")
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .expect("timestamp column")
        .values();
    assert_eq!(times, expected_times);
    assert!(
        batch.schema().index_of("data_tenant_id").is_err(),
        "no per-row tenant column is written"
    );
}

/// Every sealed artifact carries Iceberg metrics that agree with the exact
/// footer it closed, plus the fingerprint of the schema it was sealed with.
///
/// The metrics exist so a promoter never has to reopen the object. That is
/// only safe if they are the footer's own numbers, so this compares each
/// projected value against the footer read back from the file rather than
/// against the values the encoder was handed.
///
/// # Panics
///
/// Panics when a projected metric contradicts the footer, when the split
/// offsets do not name the artifact's row groups, or when the recorded
/// fingerprint is not the sealed schema's.
#[test]
fn sealed_artifacts_carry_footer_agreeing_iceberg_metrics() {
    let tenant = DataTenantId::new_v7();
    let day = crate::test_support::day_partition(2026, 7, 14);
    let schema = Arc::new(Schema::new(vec![
        Field::new("service", DataType::Utf8, false),
        Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        ),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["api"; 4])),
            Arc::new(
                TimestampMicrosecondArray::from(vec![10, 20, 30, 40]).with_timezone("+00:00"),
            ),
        ],
    )
    .expect("stored batch");
    let frozen = FrozenMemtable {
        seal_id: 7,
        seal_key: SealKey::new(
            tenant,
            TableRef::new(BifrostNamespace::Bifrost, "promotion_metrics"),
            day,
        ),
        shard_id: 0,
        schema: Arc::clone(&schema),
        batches: vec![batch].into(),
        statistics: Arc::default(),
        metas: vec![],
        opened_at: std::time::Instant::now(),
        closed_at: std::time::Instant::now(),
        arrow_bytes: 0,
        charge: Arc::default(),
        usage: None,
        oldest_usage_at_micros: None,
    };
    let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
        .expect("tenant binding");
    let (_scratch, encoded) = encode_for_test(&frozen, &binding, tenant);
    let artifact = &encoded.artifacts[0];

    let run = sealed(artifact.local_file().expect("local artifact"));
    let footer = run.footer();
    let footer_rows = footer.row_count();

    let metrics = &artifact.data_file_metrics;
    assert_eq!(metrics.record_count, footer_rows);
    assert_eq!(metrics.file_size_in_bytes, artifact.file_size);
    assert_eq!(
        metrics.split_offsets, None,
        "a Vortex object has no row groups to offset"
    );
    let sizes = footer
        .compressed_field_sizes()
        .expect("the footer attributes field sizes");
    for (field_id, size) in &metrics.column_sizes {
        let name = schema
            .field(usize::try_from(*field_id - 1).expect("field id is positive"))
            .name();
        assert_eq!(
            Some(*size),
            sizes.get(&vortex::dtype::FieldPath::from_name(name.as_str()))
        );
    }
    assert_eq!(metrics.value_counts.len(), schema.fields().len());
    assert!(
        metrics
            .value_counts
            .values()
            .all(|count| *count == footer_rows)
    );
    assert_eq!(metrics.lower_bounds.len(), schema.fields().len());
    assert_eq!(metrics.upper_bounds.len(), schema.fields().len());
    assert_eq!(
        artifact.schema_fingerprint,
        hex::encode(
            crate::schema::SchemaFingerprint::from_arrow_schema_exact(schema.as_ref()).0
        )
    );
}

/// Generation encoding sorts every stored batch together, records the
/// authenticated tenant in the footer, numbers artifacts from zero, and refuses a
/// mismatched tenant before materialization.
///
/// The generation is the encoding unit: its stored batches are one sorted
/// output, not one artifact per batch. Sorting across the whole generation
/// is what a claim's merge later relies on, so proving the interleaved
/// timestamps come back globally ordered is proving that contract, not
/// merely that one batch sorted.
///
/// # Panics
///
/// Panics when the rows are not globally ordered, when an artifact is not
/// numbered from zero, or when a tenant that does not match the binding is
/// allowed to materialize rows.
#[test]
fn generation_encoding_preserves_sort_tenant_and_artifact_identity() {
    let tenant = DataTenantId::new_v7();
    let day = crate::test_support::day_partition(2026, 7, 14);
    let schema = Arc::new(Schema::new(vec![Field::new(
        "event_time",
        DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
        false,
    )]));
    let stored_batch = |timestamps: Vec<i64>| {
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(
                TimestampMicrosecondArray::from(timestamps).with_timezone("+00:00"),
            )],
        )
        .expect("stored batch")
    };
    let frozen = FrozenMemtable {
        seal_id: 42,
        seal_key: SealKey::new(
            tenant,
            TableRef::new(BifrostNamespace::Bifrost, "sorted_generations"),
            day,
        ),
        shard_id: 4,
        schema: Arc::clone(&schema),
        batches: vec![stored_batch(vec![40, 10]), stored_batch(vec![30, 20])].into(),
        statistics: Arc::default(),
        metas: vec![],
        opened_at: std::time::Instant::now(),
        closed_at: std::time::Instant::now(),
        arrow_bytes: 0,
        charge: Arc::default(),
        usage: None,
        oldest_usage_at_micros: None,
    };
    let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
        .expect("tenant binding");

    let (_scratch, encoded) = encode_for_test(&frozen, &binding, tenant);
    assert_eq!(encoded.artifacts.len(), 1);
    assert_eq!(encoded.artifacts[0].ordinal, 0);
    assert!(
        encoded.artifacts[0]
            .object_identity
            .ends_with("-00000.vortex")
    );
    assert_encoded_rows(&encoded, tenant, &[10, 20, 30, 40]);

    let mismatch_scratch = tempfile::tempdir().expect("mismatch scratch");
    let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
    let error = encode_batch(
        &frozen,
        &binding,
        staged_plan(
            DataTenantId::new_v7(),
            mismatch_scratch.path(),
            "tenant/table/member",
            &layout,
        ),
        crate::resources::ScribeResources::for_test(),
    )
    .expect_err("mismatched tenant must fail closed");
    assert!(
        matches!(error, ScribeError::Internal { detail } if detail.contains("tenant-table binding mismatch"))
    );
}

#[test]
fn parquet_writer_partition_matches_seal_key() {
    // Regression test for C2: partition = seal_key.partition, not row min/max
    let seal_partition = crate::test_support::day_partition(2026, 7, 14);
    let tenant = DataTenantId::new_v7();
    let frozen = build_test_frozen(
        seal_partition,
        tenant,
        vec!["api", "api"],
        vec![1_000_000, 2_000_000], // timestamps don't matter for the partition
    );

    let binding =
        TenantTableBinding::resolve((frozen.seal_key.tenant, frozen.seal_key.table.clone()))
            .unwrap();
    let (_scratch, encoded) = encode_for_test(&frozen, &binding, frozen.seal_key.tenant);
    assert_eq!(encoded.partition, seal_partition.into());
}

#[test]
fn parquet_writer_honors_sort_order() {
    // Round-trip: write shuffled input, verify sort order in column stats
    let tenant = DataTenantId::new_v7();

    let frozen = build_test_frozen(
        crate::test_support::day_partition(2026, 7, 14),
        tenant,
        vec!["a", "b", "c", "d"],
        vec![400, 100, 300, 200], // Shuffled timestamps
    );

    let binding =
        TenantTableBinding::resolve((frozen.seal_key.tenant, frozen.seal_key.table.clone()))
            .unwrap();
    let (_scratch, encoded) = encode_for_test(&frozen, &binding, frozen.seal_key.tenant);

    // Re-read and verify sorted order
    let batches = read_sealed(encoded.artifacts[0].local_file().expect("local artifact"));
    let batch = concat_batches(&batches[0].schema(), &batches).unwrap();

    let service_col = batch
        .column_by_name("service")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();

    let time_col = batch
        .column_by_name("event_time")
        .unwrap()
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .unwrap();

    // Rows travel with their event time, the declared sort key.
    assert_eq!((service_col.value(0), time_col.value(0)), ("b", 100));
    assert_eq!((service_col.value(1), time_col.value(1)), ("d", 200));
    assert_eq!((service_col.value(2), time_col.value(2)), ("c", 300));
    assert_eq!((service_col.value(3), time_col.value(3)), ("a", 400));
}

/// A sealed Scribe file Blooms exactly the layout's declared `service`
/// column, so readers can prune by Bloom.
///
/// # Panics
///
/// Panics when binding, layout resolution, encoding, or reading the file back
/// fails, or the sealed Bloom set is not exactly `service`.
#[test]
fn scribe_writer_writes_declared_blooms_only() {
    let tenant = DataTenantId::new_v7();
    let frozen = build_test_frozen(
        crate::test_support::day_partition(2026, 7, 14),
        tenant,
        vec!["api", "api"],
        vec![1_000_000, 2_000_000],
    );

    let binding =
        TenantTableBinding::resolve((frozen.seal_key.tenant, frozen.seal_key.table.clone()))
            .unwrap();
    let scratch = tempfile::tempdir().expect("test scratch");
    let layout = PhysicalLayout::resolve(
        "bifrost.bifrost.test",
        frozen.schema.as_ref(),
        Some(&crate::tables::hourly_layout(
            "event_time",
            vec![crate::tables::sort_asc("event_time")],
            &["service"],
        )),
    )
    .expect("service is a Bloom-eligible column");
    let encoded = encode_batch(
        &frozen,
        &binding,
        staged_plan(
            frozen.seal_key.tenant,
            scratch.path(),
            "s3://bucket/table/day=2026-07-14/scribe-test-0",
            &layout,
        ),
        crate::resources::ScribeResources::for_test(),
    )
    .expect("Scribe Parquet encode");

    let path = encoded.artifacts[0].local_file().expect("local artifact");
    assert_eq!(
        bloomed_columns(path),
        vec!["service".to_owned()],
        "exactly the declared column carries a Bloom"
    );
    let run = sealed(path);
    assert!(
        run.column_units("service").expect("service").bloom,
        "a declared Bloom column must have a bloom filter"
    );
    let event_time = run.column_units("event_time").expect("event_time");
    assert!(
        !event_time.bloom,
        "an undeclared column must not be Bloomed"
    );
    assert!(event_time.zones > 0, "page index metadata not found");
}

/// The columns a sealed artifact's footer carries Bloom layouts for, in
/// name order.
///
/// # Panics
/// Panics when the artifact cannot be opened or its seal is invalid.
fn bloomed_columns(path: &Path) -> Vec<String> {
    crate::vortex::evidence::bloom_columns(sealed(path).footer())
        .into_iter()
        .collect()
}

/// Six `service`, nullable `environment`, and `event_time` rows with
/// Iceberg field ids, in an order no sort under test keeps.
///
/// # Panics
///
/// Panics when the fixture batch does not build.
fn service_environment_time_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        with_field_id(Field::new("service", DataType::Utf8, false), 1),
        with_field_id(Field::new("environment", DataType::Utf8, true), 2),
        with_field_id(
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
            3,
        ),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec![
                "api", "web", "api", "db", "web", "api",
            ])),
            Arc::new(StringArray::from(vec![
                Some("prod"),
                None,
                Some("dev"),
                Some("prod"),
                Some("dev"),
                None,
            ])),
            Arc::new(
                TimestampMicrosecondArray::from(vec![600, 500, 400, 300, 200, 100])
                    .with_timezone("+00:00"),
            ),
        ],
    )
    .unwrap()
}

/// Reads every `(service, environment, event_time)` row of the sealed run
/// at `path`, in file order.
///
/// # Panics
///
/// Panics when the run does not read or a column is missing or mistyped.
fn service_environment_time_rows(path: &Path) -> Vec<(String, Option<String>, i64)> {
    read_sealed(path)
        .into_iter()
        .flat_map(|batch| {
            let column = |name| {
                batch
                    .column_by_name(name)
                    .unwrap()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .clone()
            };
            let (service, environment) = (column("service"), column("environment"));
            let time = batch
                .column_by_name("event_time")
                .unwrap()
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .unwrap()
                .clone();
            (0..batch.num_rows())
                .map(|row| {
                    (
                        service.value(row).to_owned(),
                        arrow::array::Array::is_valid(&environment, row)
                            .then(|| environment.value(row).to_owned()),
                        time.value(row),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
}

/// Returns, sorted, the key columns of the sealed run at `path` whose
/// physical units carry a Bloom, asserting each such Bloom admits every
/// value `rows` holds in that column.
///
/// # Panics
///
/// Panics when the run does not open, a column or probe fails, or a Bloom
/// rules out a held value.
fn probed_bloom_columns(
    path: &Path,
    blooms: &[&str],
    rows: &[(String, Option<String>, i64)],
) -> Vec<String> {
    let run = sealed(path);
    let mut physical = Vec::new();
    for name in ["service", "environment"] {
        if !run.column_units(name).expect("column").bloom {
            continue;
        }
        for (service, environment, _) in rows {
            let held = if name == "service" {
                Some(service)
            } else {
                environment.as_ref()
            };
            if let Some(value) = held {
                assert!(
                    run.bloom_may_contain(name, value.as_bytes())
                        .expect("bloom probe"),
                    "blooms {blooms:?}: {name} never rules out held value {value}"
                );
            }
        }
        physical.push(name.to_owned());
    }
    physical.sort_unstable();
    physical
}

/// Every resolved Bloom set — empty, partial, complete, and reordered —
/// encodes the same rows in the resolved scalar sort, Blooms exactly the
/// declared columns, in the table's canonical Bloom order.
///
/// # Panics
///
/// Panics when a layout does not resolve, encoding fails, the file's
/// order differs from the declared keys, or its Bloom set differs from the
/// declared one.
#[test]
fn resolved_sort_and_blooms_preserve_exact_reads() {
    let tenant = DataTenantId::new_v7();
    let batch = service_environment_time_batch();
    let schema = batch.schema();
    let frozen = frozen_from_batch(
        crate::test_support::day_partition(2026, 7, 14),
        tenant,
        batch,
    );
    let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone())).unwrap();
    // Service descending, environment ascending with nulls first, then time.
    let expected = [
        ("web", None, 500),
        ("web", Some("dev"), 200),
        ("db", Some("prod"), 300),
        ("api", None, 100),
        ("api", Some("dev"), 400),
        ("api", Some("prod"), 600),
    ];

    for blooms in [
        &[][..],
        &["service"][..],
        &["service", "environment"][..],
        &["environment", "service"][..],
    ] {
        let layout = PhysicalLayout::resolve(
            "bifrost.bifrost.test",
            schema.as_ref(),
            Some(&crate::tables::hourly_layout(
                "event_time",
                vec![
                    crate::tables::sort_desc("service"),
                    crate::tables::sort_asc_nulls_first("environment"),
                    crate::tables::sort_asc("event_time"),
                ],
                blooms,
            )),
        )
        .expect("the layout resolves");
        let scratch = tempfile::tempdir().expect("test scratch");
        let encoded = encode_batch(
            &frozen,
            &binding,
            staged_plan(
                tenant,
                scratch.path(),
                "s3://bucket/table/day=2026-07-14/scribe-test-0",
                &layout,
            ),
            crate::resources::ScribeResources::for_test(),
        )
        .expect("Scribe Parquet encode");
        let path = encoded.artifacts[0].local_file().expect("local artifact");

        let rows = service_environment_time_rows(path);
        assert_eq!(
            rows,
            expected
                .iter()
                .map(|(service, environment, time)| (
                    (*service).to_owned(),
                    environment.map(str::to_owned),
                    *time
                ))
                .collect::<Vec<_>>(),
            "blooms {blooms:?}: rows follow the resolved sort"
        );

        let mut bloomed = bloomed_columns(path);
        bloomed.sort_unstable();
        let mut declared = blooms
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        declared.sort_unstable();
        assert_eq!(
            bloomed, declared,
            "blooms {blooms:?}: exactly the declared columns carry Blooms"
        );

        let physical = probed_bloom_columns(path, blooms, &rows);
        assert_eq!(
            physical, declared,
            "blooms {blooms:?}: exactly the declared columns carry Blooms"
        );
    }
}

#[test]
fn parquet_writer_returns_envelopes_unmodified() {
    // Encoding does not touch the `ScribeAppendMeta` list
    let tenant = DataTenantId::new_v7();
    let frozen = build_test_frozen(
        crate::test_support::day_partition(2026, 7, 14),
        tenant,
        vec!["api"],
        vec![1_000_000],
    );

    let meta = crate::scribe::wal::ScribeAppendMeta {
        batch_id: [0u8; 16],
        schema_fingerprint: [0; 32],
        data_digest: [0; 16],
        data_len: 0,
        payload_digest: [0; 16],
        payload_len: 0,
        slice_index: 0,
        slice_count: 1,
        rows_accepted: 1,
        wal_lsn_min: crate::scribe::wal::WalLsn::new(0),
        wal_lsn_max: crate::scribe::wal::WalLsn::new(0),
        seal_key: "test".to_string(),
    };

    let mut frozen_with_envelopes = frozen;
    frozen_with_envelopes.metas = vec![meta.clone()];

    let binding = TenantTableBinding::resolve((
        frozen_with_envelopes.seal_key.tenant,
        frozen_with_envelopes.seal_key.table.clone(),
    ))
    .unwrap();
    let (_scratch, encoded) = encode_for_test(
        &frozen_with_envelopes,
        &binding,
        frozen_with_envelopes.seal_key.tenant,
    );

    assert_eq!(encoded.append_metas.len(), 1);
    assert_eq!(encoded.append_metas[0].batch_id, meta.batch_id);
}

/// Gathers stored batches `range` of `frozen` as one sorted candidate.
///
/// # Errors
///
/// Returns whatever [`ParquetBatchEncoder::prepare_sorted_candidate`]
/// refuses.
///
/// # Panics
///
/// Panics when the frozen tenant has no table binding.
fn gather(
    frozen: &FrozenMemtable,
    layout: &PhysicalLayout,
    memory: &crate::resources::ScribeResources,
    range: std::ops::Range<usize>,
) -> Result<RecordBatch, ScribeError> {
    let tenant = frozen.seal_key.tenant;
    let binding =
        TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone())).expect("binding");
    let rows = frozen.batches[range.clone()]
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    let candidate = FileCandidate {
        start: range.start,
        end: range.end,
        rows,
    };
    ParquetBatchEncoder {
        frozen,
        binding: &binding,
        plan: staged_plan(tenant, Path::new("unused"), "unused", layout),
        memory: memory.clone(),
    }
    .prepare_sorted_candidate(candidate)
}

/// The former whole-payload path, kept only as the equivalence reference:
/// concatenate every column of `batches`, then reorder each by the
/// layout's sort.
///
/// # Panics
///
/// Panics when the batches do not concatenate or a sort key is absent.
fn concatenated_reference(batches: &[RecordBatch], layout: &PhysicalLayout) -> RecordBatch {
    let batch = concat_batches(batches[0].schema_ref(), batches).expect("reference concat");
    let columns = sort_keys(batch.schema_ref(), layout)
        .expect("reference keys")
        .into_iter()
        .map(|(index, options)| SortColumn {
            values: Arc::clone(batch.column(index)),
            options: Some(options),
        })
        .collect::<Vec<_>>();
    let order = lexsort_to_indices(&columns, None).expect("reference order");
    RecordBatch::try_new(
        batch.schema(),
        batch
            .columns()
            .iter()
            .map(|column| arrow::compute::take(column, &order, None).expect("reference take"))
            .collect(),
    )
    .expect("reference batch")
}

/// One gathered-sort fixture row's `service`, `tag`, and `event_time` keys.
type FixtureKeys = (Option<&'static str>, Option<&'static str>, i64);

/// Builds one stored batch of [`gather_fixture`] from its row keys.
///
/// Every row advances `ordinal`, which names the row's distinct Variant
/// object; every third row's Variant and list are null.
///
/// # Panics
///
/// Panics when the Variant or the batch does not build.
fn gather_fixture_batch(
    schema: &Arc<Schema>,
    rows: &[FixtureKeys],
    ordinal: &mut i32,
) -> RecordBatch {
    let json = rows
        .iter()
        .map(|_| {
            *ordinal += 1;
            (*ordinal % 3 != 0).then(|| format!(r#"{{"row":{0},"n":{{"k":[{0}]}}}}"#, *ordinal))
        })
        .collect::<Vec<_>>();
    let items = json
        .iter()
        .enumerate()
        .map(|(at, value)| {
            value.as_ref().map(|_| {
                vec![
                    Some(*ordinal),
                    None,
                    Some(i32::try_from(at).expect("small")),
                ]
            })
        })
        .collect::<Vec<_>>();
    let json: arrow::array::ArrayRef = Arc::new(StringArray::from(json));
    let variant: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&json)
        .expect("valid JSON")
        .into();
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(StringArray::from(
                rows.iter().map(|row| row.0).collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                rows.iter().map(|row| row.1).collect::<Vec<_>>(),
            )),
            Arc::new(
                TimestampMicrosecondArray::from(
                    rows.iter().map(|row| row.2).collect::<Vec<_>>(),
                )
                .with_timezone("+00:00"),
            ),
            arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
                .expect("Variant storage casts to the stored shape"),
            Arc::new(arrow::array::ListArray::from_iter_primitive::<
                arrow::datatypes::Int32Type,
                _,
                _,
            >(items)),
        ],
    )
    .expect("fixture batch")
}

/// A frozen member of four stored batches for the gathered-sort tests.
///
/// The layout sorts `service` descending, `tag` ascending with nulls first,
/// then `event_time`. Keys repeat within and across batches, both key
/// columns hold nulls, event times straddle an hour boundary, and each row
/// carries a distinct Variant object and integer list, so any tie broken
/// differently or row taken from the wrong batch shows in the payload.
///
/// # Panics
///
/// Panics when the fixture does not assemble.
fn gather_fixture() -> (FrozenMemtable, PhysicalLayout) {
    let hour = 3_600_000_000_i64;
    let rows: [&[FixtureKeys]; 4] = [
        &[
            (Some("b"), None, hour),
            (None, Some("x"), 1),
            (Some("a"), Some("y"), hour - 1),
        ],
        &[(Some("b"), None, hour), (Some("b"), Some("x"), 1)],
        &[
            (None, None, 2),
            (Some("a"), Some("y"), hour - 1),
            (Some("c"), Some("x"), hour + 5),
        ],
        &[(Some("b"), Some("x"), 1)],
    ];
    let schema = Arc::new(Schema::new(vec![
        Field::new("service", DataType::Utf8, true),
        Field::new("tag", DataType::Utf8, true),
        Field::new(
            "event_time",
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        ),
        wyrd_types::variant::variant_field("v", true),
        Field::new(
            "items",
            DataType::List(Arc::new(Field::new_list_field(DataType::Int32, true))),
            true,
        ),
    ]));
    let mut ordinal = 0_i32;
    let batches = rows
        .iter()
        .map(|rows| gather_fixture_batch(&schema, rows, &mut ordinal))
        .collect::<Vec<_>>();
    let layout = PhysicalLayout::resolve(
        "bifrost.bifrost.test",
        &schema,
        Some(&crate::tables::hourly_layout(
            "event_time",
            vec![
                crate::tables::sort_desc("service"),
                crate::tables::sort_asc_nulls_first("tag"),
                crate::tables::sort_asc("event_time"),
            ],
            &[],
        )),
    )
    .expect("fixture layout");
    let mut frozen = frozen_from_batch(
        crate::test_support::day_partition(2026, 7, 14),
        DataTenantId::new_v7(),
        batches[0].clone(),
    );
    frozen.batches = batches.into();
    (frozen, layout)
}

/// Proves gathering payloads from the candidate's own stored batches emits
/// exactly the rows, order, ties, nulls, and nested Variant and list
/// values of the former concatenate-then-sort path, for a whole member
/// and for candidates bounded on either side of a stored-batch boundary,
/// and that the key order is the declared one.
///
/// # Panics
///
/// Panics when a gathered candidate differs from the reference or the key
/// order is not the declared one.
#[test]
fn gathered_sort_matches_concatenated_reference() {
    let (frozen, layout) = gather_fixture();
    let memory = crate::resources::ScribeResources::for_test();
    for range in [0..4, 0..2, 1..3, 2..4, 3..4] {
        let gathered = gather(&frozen, &layout, &memory, range.clone()).expect("gathers");
        assert_eq!(
            gathered,
            concatenated_reference(&frozen.batches[range.clone()], &layout),
            "{range:?}"
        );
    }

    let whole = gather(&frozen, &layout, &memory, 0..4).expect("gathers");
    let text = |name: &str| {
        whole
            .column_by_name(name)
            .expect("key column")
            .as_string::<i32>()
            .iter()
            .map(|value| value.map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let times = whole
        .column_by_name("event_time")
        .expect("time column")
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .expect("timestamps")
        .values()
        .to_vec();
    let hour = 3_600_000_000_i64;
    let keys = text("service")
        .into_iter()
        .zip(text("tag"))
        .zip(times)
        .map(|((service, tag), time)| (service, tag, time))
        .collect::<Vec<_>>();
    let some = |value: &str| Some(value.to_owned());
    assert_eq!(
        keys,
        [
            (some("c"), some("x"), hour + 5),
            (some("b"), None, hour),
            (some("b"), None, hour),
            (some("b"), some("x"), 1),
            (some("b"), some("x"), 1),
            (some("a"), some("y"), hour - 1),
            (some("a"), some("y"), hour - 1),
            (None, None, 2),
            (None, some("x"), 1),
        ]
    );
}

/// Proves a candidate's sort keys, positions, and gathered output are
/// admitted against the shared root before anything is built: a root
/// that can hold the output alone, sized from the column bytes the
/// memtable recorded on append, refuses the candidate as retryable
/// pressure, the same candidate gathers once the pressure clears, and
/// gathering returns every working byte it held.
///
/// # Panics
///
/// Panics when the constrained candidate is admitted, the refusal is not
/// `IngestBusy`, the relieved candidate fails, or working bytes leak.
#[test]
fn gathered_sort_respects_persistence_admission() {
    let (mut frozen, layout) = gather_fixture();
    frozen.statistics = frozen
        .batches
        .iter()
        .map(crate::scan_sizing::batch_statistics)
        .collect();
    let memory = crate::resources::ScribeResources::for_test();
    let used = || {
        memory
            .snapshot()
            .expect("snapshot")
            .governed_memory_used_bytes
    };
    let baseline = used();
    let output = frozen
        .statistics
        .iter()
        .flat_map(|batch| &batch.column_statistics)
        .map(|column| *column.byte_size.get_value().expect("recorded size"))
        .sum::<usize>();
    let pressure = memory
        .try_reserve_maintenance(
            crate::resources::scribe_memory::MemoryCategory::Persistence,
            memory.limit_bytes() - baseline - output,
        )
        .expect("the pressure fits the root");

    let refused = gather(&frozen, &layout, &memory, 0..4).expect_err("no room for the keys");
    assert!(
        matches!(refused, ScribeError::IngestBusy { .. }),
        "{refused:?}"
    );

    drop(pressure);
    assert_eq!(used(), baseline);
    let gathered = gather(&frozen, &layout, &memory, 0..4).expect("relieved");
    assert_eq!(gathered.num_rows(), 9);
    assert_eq!(used(), baseline, "gathering returns its working bytes");
}

#[test]
fn sort_batch_uses_one_key_for_every_table() {
    let schema = Arc::new(Schema::new(vec![
        arrow::datatypes::Field::new("service", DataType::Utf8, false),
        arrow::datatypes::Field::new(
            "event_time",
            DataType::Timestamp(
                arrow::datatypes::TimeUnit::Microsecond,
                Some("+00:00".into()),
            ),
            false,
        ),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["c", "b", "a"])),
            Arc::new(TimestampMicrosecondArray::from(vec![3, 2, 1]).with_timezone("+00:00")),
        ],
    )
    .unwrap();

    let layout = crate::tables::hourly_test_layout(batch.schema().as_ref());
    let tenant = DataTenantId::new_v7();
    let frozen = frozen_from_batch(
        crate::test_support::day_partition(2026, 7, 14),
        tenant,
        batch,
    );
    let sorted = gather(
        &frozen,
        &layout,
        &crate::resources::ScribeResources::for_test(),
        0..1,
    )
    .unwrap();
    let services = sorted
        .column_by_name("service")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    let times = sorted
        .column_by_name("event_time")
        .unwrap()
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .unwrap();
    assert_eq!((services.value(0), times.value(0)), ("a", 1));
    assert_eq!((services.value(1), times.value(1)), ("b", 2));
    assert_eq!((services.value(2), times.value(2)), ("c", 3));
}

