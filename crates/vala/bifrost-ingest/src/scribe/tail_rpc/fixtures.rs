//! Live-tail fixtures shared by Scribe's tests and the Oracle follower tests
//! above it. Compiled only for tests and `test-support`.

use std::sync::Arc;

use arrow::array::{Int64Array, RecordBatch};
use arrow::datatypes::{DataType, Field, Schema};
use wyrd_spec::DataTenantId;

use super::FetchLiveTailService;
use crate::scribe::wal::WalLsn;
use crate::stream_identity::{NodeId, StreamIdentity, WriterEpoch};

/// Writes `rows` as one staged run under `directory`, sealed for
/// `tenant` the way every staged run Scribe writes is.
///
/// # Panics
/// Panics when the fixture cannot write its own run.
pub fn write_staged_run(
    directory: &std::path::Path,
    rows: &RecordBatch,
    tenant: DataTenantId,
) -> std::path::PathBuf {
    let run = directory.join("run-0.vortex");
    // One row per zone, so each row is an independently prunable unit.
    let mut writer = crate::vortex::BifrostVortexWriter::try_new_with_row_block_size(
        Vec::new(),
        rows.schema_ref(),
        crate::vortex::tests::FIXTURE_OBJECT,
        &[],
        1,
    )
    .expect("staged run writer");
    writer.write(rows).expect("staged run rows");
    let bytes = writer.finish(tenant, None).expect("staged run seals").2;
    std::fs::write(&run, bytes).expect("staged run file");
    run
}

/// Takes one coherent capture of `binding` with a one-minute deadline.
///
/// # Panics
/// Panics when the capture cannot be taken.
pub(crate) async fn capture_of(
    service: &FetchLiveTailService,
    binding: &super::TenantTableBinding,
) -> crate::scribe::memtable::LiveCapture {
    service
        .capture(
            binding,
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        )
        .await
        .expect("the live capture is taken")
}

/// The permission digest fixture captures are taken under.
///
/// # Panics
/// Panics when the fixture text is outside the digest contract.
#[must_use]
pub fn permission_digest() -> wyrd_spec::vala::api::QueryAuditDigest {
    wyrd_spec::vala::api::QueryAuditDigest::new("fixture-permissions").expect("a fixture digest")
}

/// `binding` as the registered table of a fixture capture, with no columns.
#[must_use]
pub fn registered(binding: super::TenantTableBinding) -> crate::catalog::RegisteredTable {
    crate::catalog::RegisteredTable::for_test(binding, Arc::new(Schema::empty()))
}

/// Required fields that select captured columns by name, unchanged.
///
/// The fields carry no field id, so their placeholder type is never
/// read: each resolves to the captured column of its name.
pub fn named_fields<'a>(names: impl IntoIterator<Item = &'a str>) -> arrow::datatypes::Fields {
    names
        .into_iter()
        .map(|name| arrow::datatypes::Field::new(name, arrow::datatypes::DataType::Null, true))
        .collect()
}

/// Captures `request`'s table, retains the capture for its query, and
/// returns the request naming that capture.
///
/// # Panics
/// Panics when the capture cannot be taken or retained.
pub async fn captured(
    service: &FetchLiveTailService,
    request: &super::FetchLiveTailRequest,
) -> super::FetchLiveTailRequest {
    let capture = capture_of(service, &request.binding).await;
    let capture_id = service
        .retain(
            (request.query_id, permission_digest()),
            registered(request.binding.clone()),
            capture,
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        )
        .expect("the capture is retained");
    super::FetchLiveTailRequest {
        capture_id,
        ..request.clone()
    }
}

/// One frozen generation whose rows are both in the memtable and in a
/// registered staged run, served by a direct-memtable tail service.
pub struct StagedGenerationFixture {
    /// Service reading the memtable and the registry.
    pub service: Arc<FetchLiveTailService>,
    /// Memtable holding the frozen generation.
    pub memtable: Arc<crate::scribe::memtable::Memtable>,
    /// Registry naming the generation's staged runs.
    pub registry: Arc<crate::scribe::hot_source::ScribeHotSourceRegistry>,
    /// Seal key of the generation.
    pub key: crate::scribe::seal_key::SealKey,
    /// The staged generation.
    pub generation: crate::scribe::hot_source::GenerationOrdinal,
    /// Staged member holding the runs.
    pub member: crate::scribe::assembly::StagedMemberId,
    /// Request reading the generation's day.
    pub request: super::FetchLiveTailRequest,
    /// Directory owning the staged run; the run is deleted when it drops.
    pub directory: tempfile::TempDir,
}

/// Builds a [`StagedGenerationFixture`] holding rows `[1, 2, 3]`.
///
/// # Panics
/// Panics when any fixture step fails.
pub fn staged_generation_fixture() -> StagedGenerationFixture {
    staged_generation_fixture_with_runs(1)
}

/// The append metadata of one fresh single-slice, three-row batch at WAL LSN 1
/// under `key`.
pub(crate) fn three_row_append_meta(
    key: &crate::scribe::seal_key::SealKey,
) -> crate::scribe::wal::ScribeAppendMeta {
    crate::scribe::wal::ScribeAppendMeta {
        batch_id: *uuid::Uuid::now_v7().as_bytes(),
        schema_fingerprint: [0; 32],
        data_digest: [0; 16],
        data_len: 0,
        payload_digest: [0; 16],
        payload_len: 0,
        slice_index: 0,
        slice_count: 1,
        rows_accepted: 3,
        wal_lsn_min: WalLsn::new(1),
        wal_lsn_max: WalLsn::new(1),
        seal_key: key.to_string(),
    }
}

/// Builds a [`StagedGenerationFixture`] whose generation is staged as
/// `runs` identical runs of rows `[1, 2, 3]`, one row group per row.
///
/// # Panics
/// Panics when any fixture step fails.
pub fn staged_generation_fixture_with_runs(runs: usize) -> StagedGenerationFixture {
    use crate::catalog::TableRef;
    use crate::scribe::assembly::StagedMemberId;
    use crate::scribe::hot_source::{HotAuthority, ScribeHotSourceRegistry};
    use crate::scribe::memtable::Memtable;
    use crate::scribe::seal_key::SealKey;

    let tenant = DataTenantId::new_v7();
    let day = crate::test_support::day_partition(2026, 7, 14);
    let stream = StreamIdentity::new(NodeId::generate(), WriterEpoch::new(1));
    let table = TableRef::new(crate::namespaces::BifrostNamespace::Bifrost, "events");
    let key = SealKey::new(tenant, table.clone(), day);
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let rows = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![1_i64, 2, 3]))],
    )
    .expect("fixture batch");
    let registry = Arc::new(ScribeHotSourceRegistry::new());
    let memtable = Arc::new(Memtable::new().with_hot_sources(0, Arc::clone(&registry)));
    memtable
        .insert(&key, three_row_append_meta(&key), rows.clone())
        .expect("fixture batch inserts");
    memtable.freeze(&key).expect("fixture generation freezes");
    let [(generation, HotAuthority::Memtable)] = registry
        .live_generations(&key)
        .expect("registry is readable")[..]
    else {
        panic!("freezing registers exactly one memtable-authoritative generation");
    };

    let directory = tempfile::tempdir().expect("staged run directory");
    let run = write_staged_run(directory.path(), &rows, tenant);
    let runs = (0..runs)
        .map(|index| {
            let copy = directory.path().join(format!("run-copy-{index}.vortex"));
            std::fs::copy(&run, &copy).expect("fixture staged run copies");
            copy
        })
        .collect();
    let member = StagedMemberId::new(0, generation.get());
    registry
        .advance(
            &key,
            generation,
            HotAuthority::StagedRun {
                member,
                runs,
                bytes: 4_096,
                footers: crate::scribe::hot_source::RunFooters::default(),
                wal: (WalLsn::new(1), WalLsn::new(1)),
            },
        )
        .expect("the generation moves to its staged runs");

    let service = Arc::new(
        FetchLiveTailService::new(stream, Arc::clone(&memtable))
            .with_hot_sources(Arc::clone(&registry)),
    );
    let binding =
        super::TenantTableBinding::resolve((tenant, table)).expect("fixture binding resolves");
    let request = super::FetchLiveTailRequest {
        pruning: None,
        requirements: None,
        memory: Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default()),
        binding,
        target_stream: stream,
        query_id: uuid::Uuid::new_v4(),
        capture_id: uuid::Uuid::nil(),
        start_partition: day,
        end_partition: day,
        required_fields: named_fields(["value"]),
    };
    StagedGenerationFixture {
        service,
        memtable,
        registry,
        key,
        generation,
        member,
        request,
        directory,
    }
}
