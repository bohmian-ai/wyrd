//! The Citation Index reuses one canonical extraction per tenant document
//! across lookups, consumers and processes, and never publishes a failure.

use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use vala_verify::blocks::BlockError;
use wyrd_extract::{EXTRACT_VERSION, ExtractError, ExtractLimits, Extraction};
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::DataTenantId;
use wyrd_spec::MediaFormat;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::storage::ObjectDetail;
use wyrd_storage::{BackendConfig, LocalSigner, StorageHandle, StorageSettings, tenant_path};
use wyrd_testing::bifrost::object_reads::{ObjectReadProbe, PutFault, ReadStall};

use super::{CitationIndex, IndexCounts, profile};
use wyrd_spec::card::verifier::extract::ExtractOutput;

/// The building-block sample PDF, the bytes an SDK upload stores.
///
/// # Panics
/// Panics when the fixture is missing.
fn sample_pdf() -> Vec<u8> {
    std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/cards/verifier_building_blocks/samples/sample.pdf"
    ))
    .expect("the sample PDF fixture")
}

/// Local storage under a fresh root, kept alive by the returned directory.
///
/// # Panics
/// Panics when the root cannot be created.
fn storage() -> (TempDir, Arc<StorageHandle>) {
    let root = TempDir::new().expect("storage root");
    let signer = LocalSigner::new(root.path().to_path_buf()).expect("local signer");
    (root, Arc::new(StorageHandle::new(signer)))
}

/// Local storage under a fresh root whose data plane runs through a probe
/// that records every put and fails or holds an armed one, kept alive by the
/// returned directory.
///
/// # Panics
/// Panics when the root or the handle cannot be built.
async fn probed_storage() -> (TempDir, Arc<StorageHandle>, Arc<ObjectReadProbe>) {
    let root = TempDir::new().expect("storage root");
    let settings = StorageSettings {
        backend: BackendConfig::Local {
            root: root.path().to_path_buf(),
        },
        require_encryption: false,
        presign_ttl: Duration::from_mins(10),
        part_size_bytes: 16 * 1024 * 1024,
        multipart_threshold_bytes: 64 * 1024 * 1024,
    };
    let local = wyrd_storage::factory::build_signer(&settings.backend)
        .await
        .expect("local signer")
        .objects()
        .expect("local store");
    let probe = ObjectReadProbe::new(local);
    let storage = StorageHandle::from_settings_with_store(settings, Arc::clone(&probe) as _)
        .await
        .expect("probed storage");
    (root, storage, probe)
}

/// The storage prefix of `tenant`'s index objects.
fn index_prefix(tenant: DataTenantId) -> String {
    format!("{tenant}/citation-index/")
}

/// The counts `extracted`, `storage_hit`, `memory_hit` as one value.
const fn counts(extracted: u64, storage_hit: u64, memory_hit: u64) -> IndexCounts {
    IndexCounts {
        memory_hit,
        storage_hit,
        extracted,
        waited: 0,
    }
}

/// One lookup of `bytes` as a PDF on a blocking thread, as the hosted
/// consumers make it.
///
/// # Panics
/// Panics when the blocking thread panics.
async fn lookup(
    index: &Arc<CitationIndex>,
    storage: &Arc<StorageHandle>,
    tenant: DataTenantId,
    bytes: &[u8],
) -> Result<ExtractOutput, BlockError> {
    lookup_as(
        index,
        storage,
        tenant,
        bytes,
        MediaFormat::Pdf,
        ExtractLimits::default(),
    )
    .await
    .map(|found| found.expect("the sample extracts"))
}

/// [`lookup`] of `bytes` read as `format` under `limits`, keeping the
/// extractor's refusal.
///
/// # Panics
/// Panics when the blocking thread panics.
async fn lookup_as(
    index: &Arc<CitationIndex>,
    storage: &Arc<StorageHandle>,
    tenant: DataTenantId,
    bytes: &[u8],
    format: MediaFormat,
    limits: ExtractLimits,
) -> Result<Result<ExtractOutput, ExtractError>, BlockError> {
    let (index, storage, bytes) = (Arc::clone(index), Arc::clone(storage), bytes.to_vec());
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        index
            .output(&storage, &runtime, tenant, &bytes, format, &limits)
            .map(|found| found.map(|indexed| indexed.output.clone()))
    })
    .await
    .expect("the lookup thread")
}

/// The index object profile of a PDF read under the default limits.
fn pdf_profile() -> String {
    profile(MediaFormat::Pdf, &ExtractLimits::default())
}

/// One build serves later lookups from memory, and a new process over the
/// same storage reads it once from storage and then from memory, never
/// extracting again; every lookup yields the extractor's exact output.
///
/// # Panics
/// Panics when a lookup extracts again or returns another output.
#[tokio::test(flavor = "multi_thread")]
async fn one_build_serves_memory_storage_and_a_restarted_process() {
    let (_root, storage) = storage();
    let tenant = DataTenantId::new_v7();
    let pdf = sample_pdf();
    let expected = Extraction::new(&ExtractLimits::default())
        .run(&pdf, MediaFormat::Pdf)
        .expect("the sample extracts");
    let first = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    assert_eq!(
        lookup(&first, &storage, tenant, &pdf).await.expect("built"),
        expected
    );
    assert_eq!(first.counts(), counts(1, 0, 0));
    assert_eq!(
        lookup(&first, &storage, tenant, &pdf).await.expect("hit"),
        expected
    );
    assert_eq!(first.counts(), counts(1, 0, 1));
    let restarted = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    assert_eq!(
        lookup(&restarted, &storage, tenant, &pdf)
            .await
            .expect("stored"),
        expected
    );
    assert_eq!(restarted.counts(), counts(0, 1, 0));
    assert_eq!(
        lookup(&restarted, &storage, tenant, &pdf)
            .await
            .expect("hit"),
        expected
    );
    assert_eq!(restarted.counts(), counts(0, 1, 1));
}

/// Equal bytes of another tenant, changed bytes, and another extractor
/// version each select their own entry, keyed by the digest the index
/// computed rather than any claimed one.
///
/// A stored object of a prior extractor version for the same tenant and
/// bytes, holding a distinguishable output that the current version's path
/// would serve, is never read: the lookup extracts afresh.
///
/// # Panics
/// Panics when a distinct key reuses another's entry or object.
#[tokio::test(flavor = "multi_thread")]
async fn tenants_bytes_and_versions_never_share_an_entry() {
    let (root, storage) = storage();
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());
    let pdf = sample_pdf();
    lookup(&index, &storage, tenant, &pdf).await.expect("built");
    lookup(&index, &storage, other, &pdf).await.expect("built");
    let changed = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/cards/verifier_building_blocks/samples/three-pages.pdf"
    ))
    .expect("the three-page PDF fixture");
    lookup(&index, &storage, tenant, &changed)
        .await
        .expect("built");
    assert_eq!(index.counts(), counts(3, 0, 0));
    for (owner, bytes) in [(tenant, &pdf), (other, &pdf), (tenant, &changed)] {
        let path = tenant_path::citation_index(owner, &Sha256Hex::digest(bytes), &pdf_profile())
            .expect("valid path");
        assert!(root.path().join(&path.full).is_file(), "{}", path.full);
    }
    let next_version = pdf_profile().replacen(EXTRACT_VERSION, "wyrd-extract/2", 1);
    let next = tenant_path::citation_index(tenant, &Sha256Hex::digest(&pdf), &next_version)
        .expect("valid path");
    assert!(!root.path().join(&next.full).exists());

    let limits = ExtractLimits::default();
    let expected = Extraction::new(&limits)
        .run(&pdf, MediaFormat::Pdf)
        .expect("the sample extracts");
    let planted = Extraction::new(&limits)
        .run(&changed, MediaFormat::Pdf)
        .expect("the three pages extract");
    assert_ne!(planted, expected, "the planted output is distinguishable");
    let plant = |owner: DataTenantId, profile: String| {
        let path = tenant_path::citation_index(owner, &Sha256Hex::digest(&pdf), &profile)
            .expect("valid path");
        let body = serde_json::to_vec(&planted).expect("output serializes");
        let storage = Arc::clone(&storage);
        async move {
            storage
                .put_object(&path, body, ObjectDetail::default())
                .await
                .expect("the object is planted");
        }
    };
    let prior_version = pdf_profile().replacen(EXTRACT_VERSION, "wyrd-extract/0", 1);
    assert_ne!(prior_version, pdf_profile());
    let (upgraded, current) = (DataTenantId::new_v7(), DataTenantId::new_v7());
    plant(upgraded, prior_version).await;
    plant(current, pdf_profile()).await;
    let restarted = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    assert_eq!(
        lookup(&restarted, &storage, current, &pdf)
            .await
            .expect("stored"),
        planted,
        "an object at the current version's path is what a lookup serves"
    );
    assert_eq!(restarted.counts(), counts(0, 1, 0));
    assert_eq!(
        lookup(&restarted, &storage, upgraded, &pdf)
            .await
            .expect("built"),
        expected,
        "the prior version's object is never read"
    );
    assert_eq!(restarted.counts(), counts(1, 1, 0));
}

/// Equal bytes read as another format extract as that format, and a
/// document indexed under looser limits is refused by a process whose
/// limits refuse it cold, rather than served from the stored entry.
///
/// # Panics
/// Panics when a format or limit reuses another profile's entry.
#[tokio::test(flavor = "multi_thread")]
async fn formats_and_limits_select_their_own_entry() {
    let (_root, storage) = storage();
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let tenant = DataTenantId::new_v7();
    let json = br#"{"policy": "refunds within 30 days"}"#;
    let limits = ExtractLimits::default();
    let text = lookup_as(&index, &storage, tenant, json, MediaFormat::Text, limits)
        .await
        .expect("no infrastructure failure");
    let value = lookup_as(&index, &storage, tenant, json, MediaFormat::Json, limits)
        .await
        .expect("no infrastructure failure");
    assert!(matches!(text, Ok(ExtractOutput::Text { .. })), "{text:?}");
    assert!(matches!(value, Ok(ExtractOutput::Json { .. })), "{value:?}");
    assert_eq!(index.counts(), counts(2, 0, 0));

    let pages = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/cards/verifier_building_blocks/samples/three-pages.pdf"
    ))
    .expect("the three-page PDF fixture");
    lookup_as(&index, &storage, tenant, &pages, MediaFormat::Pdf, limits)
        .await
        .expect("no infrastructure failure")
        .expect("the three pages extract");
    let restarted = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let one_page = ExtractLimits {
        extract_max_pages: 1,
        ..ExtractLimits::default()
    };
    let refused = lookup_as(
        &restarted,
        &storage,
        tenant,
        &pages,
        MediaFormat::Pdf,
        one_page,
    )
    .await
    .expect("no infrastructure failure");
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(restarted.counts(), IndexCounts::default());
}

/// Independent servers can both miss before either publishes. The late
/// writer must accept the winning object without replacing it.
///
/// # Panics
/// Panics if the writers fail to race, either lookup fails, the object is
/// overwritten, or a fresh index cannot reuse the published extraction.
#[tokio::test(flavor = "multi_thread")]
async fn independent_indexes_publish_once_when_both_miss() {
    let (_root, storage, probe) = probed_storage().await;
    let tenant = DataTenantId::new_v7();
    let pdf = sample_pdf();
    let new_index = || Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), 0));
    let (first, second) = (new_index(), new_index());
    let prefix = index_prefix(tenant);
    let held = Arc::new(ReadStall::default());
    probe.arm_put(&prefix, PutFault::Stall(Arc::clone(&held)));

    let race = tokio::time::timeout(Duration::from_secs(30), async {
        held.wait_until_reached().await;
        lookup(&second, &storage, tenant, &pdf).await
    });
    let (late, winner) = tokio::join!(lookup(&first, &storage, tenant, &pdf), async {
        let result = race.await;
        held.release();
        result
    });
    let published = winner
        .expect("second writer finishes first")
        .expect("published");
    assert_eq!(late.expect("occupied key is a success"), published);
    assert_eq!(probe.puts_under(&prefix), 2);
    assert_eq!(probe.create_conflicts(), 1);

    let fresh = new_index();
    assert_eq!(
        lookup(&fresh, &storage, tenant, &pdf)
            .await
            .expect("reload"),
        published
    );
    assert_eq!(fresh.counts(), counts(0, 1, 0));
}

/// A miss arriving while another lookup of its key is mid-build waits on
/// that build instead of building again, and shares its output; every
/// charge returns once the outputs are dropped.
///
/// The first lookup is held inside its index write before the second
/// starts; the second is counted as waiting while the first is still held,
/// and the held write is then the only index write the two make.
///
/// # Panics
/// Panics when the waiter builds or writes, outputs differ, or memory stays
/// charged.
#[tokio::test(flavor = "multi_thread")]
async fn a_miss_during_an_outstanding_build_waits_for_it_and_builds_nothing() {
    let (_root, storage, probe) = probed_storage().await;
    let memory = ByteLedger::new(u64::MAX);
    let index = Arc::new(CitationIndex::new(memory.clone(), 0));
    let tenant = DataTenantId::new_v7();
    let pdf = sample_pdf();
    let held = Arc::new(ReadStall::default());
    probe.arm_put(&index_prefix(tenant), PutFault::Stall(Arc::clone(&held)));

    let builder = tokio::spawn({
        let (index, storage, pdf) = (Arc::clone(&index), Arc::clone(&storage), pdf.clone());
        async move { lookup(&index, &storage, tenant, &pdf).await }
    });
    held.wait_until_reached().await;
    let waiter = tokio::spawn({
        let (index, storage, pdf) = (Arc::clone(&index), Arc::clone(&storage), pdf.clone());
        async move { lookup(&index, &storage, tenant, &pdf).await }
    });
    let registered = async {
        while index.counts().waited < 1 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), registered)
        .await
        .expect("the waiter joins the outstanding build");
    assert_eq!(
        index.counts(),
        IndexCounts {
            waited: 1,
            ..IndexCounts::default()
        },
        "nothing has finished"
    );
    assert_eq!(probe.puts_under(&index_prefix(tenant)), 1);
    held.release();

    let built = builder.await.expect("builder").expect("built");
    let waited = waiter.await.expect("waiter").expect("waited");
    assert_eq!(built, waited);
    // Nothing is retained, so the waiter reads the builder's stored object.
    assert_eq!(
        index.counts(),
        IndexCounts {
            waited: 1,
            ..counts(1, 1, 0)
        }
    );
    assert_eq!(
        probe.puts_under(&index_prefix(tenant)),
        1,
        "the waiter never writes"
    );
    assert_eq!(memory.used(), 0, "every charge returned");
}

/// An output larger than the retention budget stays usable: it is served
/// from storage each time instead of memory.
///
/// # Panics
/// Panics when an unretainable output is refused or retained.
#[tokio::test(flavor = "multi_thread")]
async fn outputs_over_the_retention_budget_stay_usable_from_storage() {
    let (_root, storage) = storage();
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), 1));
    let tenant = DataTenantId::new_v7();
    let pdf = sample_pdf();
    for _ in 0..3 {
        lookup(&index, &storage, tenant, &pdf)
            .await
            .expect("usable");
    }
    assert_eq!(index.counts(), counts(1, 2, 0));
}

/// Empty CSV cells cost no extracted text, but each has a serialized value.
/// The typed table fits the same ledger on build and restart, even when
/// a second full JSON tree would leave no room for the typed rows.
///
/// # Panics
/// Panics if the table changes, is republished, or escapes the memory budget.
#[tokio::test(flavor = "multi_thread")]
async fn sparse_csv_reloads_after_restart_without_another_write() {
    let csv = format!("{}\n", ",".repeat(95)).repeat(32_768);
    let limits = ExtractLimits {
        extract_text_max_bytes: 1024,
        ..ExtractLimits::default()
    };
    // The encoded body fits in 64 MiB but the decoded cells alone need 72 MiB.
    let built = restart(
        csv.as_bytes(),
        MediaFormat::Csv,
        limits,
        128 << 20,
        64 << 20,
    )
    .await;
    let ExtractOutput::Csv { rows } = built else {
        panic!("expected CSV rows");
    };
    assert_eq!(rows.len(), 32_768);
    assert!(rows.iter().all(|row| row.len() == 96));
}

/// Repeated small paragraphs fit as typed Word blocks even when a second
/// document-sized JSON tree would exhaust the restart budget.
///
/// # Panics
/// Panics if a paragraph is lost, a refused build publishes, or reload fails.
#[tokio::test(flavor = "multi_thread")]
async fn docx_reloads_after_restart_without_another_write() {
    let paragraphs = "<w:p><w:r><w:t>x</w:t></w:r></w:p>".repeat(4096);
    let xml = format!("<w:document><w:body>{paragraphs}</w:body></w:document>");
    let docx = super::super::zipped(&[("word/document.xml", &xml)]);
    let built = restart(
        &docx,
        MediaFormat::Docx,
        ExtractLimits::default(),
        1280 << 10,
        256 << 10,
    )
    .await;
    let ExtractOutput::Docx { blocks } = built else {
        panic!("expected Word blocks");
    };
    assert_eq!(blocks.len(), 4096);
}

/// Publish once with enough cold working room, then read with no retention
/// and a budget that fits the stored body and typed output together.
///
/// # Panics
/// Panics if pressure leaks a charge, publishes a failed build or prevents retry.
async fn restart(
    bytes: &[u8],
    format: MediaFormat,
    limits: ExtractLimits,
    budget: u64,
    available: u64,
) -> ExtractOutput {
    let (_root, storage, probe) = probed_storage().await;
    let tenant = DataTenantId::new_v7();
    let memory = ByteLedger::new(128 << 20);
    let first = Arc::new(CitationIndex::new(memory.clone(), 0));
    let pressure = memory
        .try_charge(memory.available() - 1024)
        .expect("apply cold pressure");
    assert!(matches!(
        lookup_as(&first, &storage, tenant, bytes, format, limits).await,
        Err(BlockError::Busy { .. })
    ));
    assert_eq!(probe.puts_under(&index_prefix(tenant)), 0);
    assert_eq!(memory.used(), pressure.bytes());
    drop(pressure);
    let built = lookup_as(&first, &storage, tenant, bytes, format, limits)
        .await
        .expect("cold lookup")
        .expect("the document extracts");
    assert_eq!(first.counts(), counts(1, 0, 0));
    assert_eq!(probe.puts_under(&index_prefix(tenant)), 1);
    drop(first);
    assert_eq!(memory.used(), 0);

    let memory = ByteLedger::new(budget);
    let restarted = Arc::new(CitationIndex::new(memory.clone(), 0));
    let runtime = tokio::runtime::Handle::current();
    let reload = || {
        tokio::task::block_in_place(|| {
            restarted.output(&storage, &runtime, tenant, bytes, format, &limits)
        })
    };
    let pressure = memory
        .try_charge(budget - available)
        .expect("apply pressure");
    assert!(matches!(reload(), Err(BlockError::Busy { .. })));
    assert_eq!(
        memory.used(),
        pressure.bytes(),
        "failed reload releases its charge"
    );
    assert_eq!(restarted.counts(), IndexCounts::default());
    drop(pressure);

    let stored = reload()
        .expect("restart lookup")
        .expect("the document reloads");
    assert_eq!(restarted.counts(), counts(0, 1, 0));
    assert_eq!(probe.puts_under(&index_prefix(tenant)), 1);
    assert_eq!(stored.output, built);
    let slots = match &stored.output {
        ExtractOutput::Csv { rows } => rows
            .iter()
            .map(|row| std::mem::size_of_val(row.as_slice()))
            .sum(),
        ExtractOutput::Docx { blocks } => std::mem::size_of_val(blocks.as_slice()),
        _ => panic!("unexpected structured output"),
    };
    assert!(memory.used() >= slots as u64);
    drop(stored);
    assert_eq!(memory.used(), 0);
    built
}

/// Refuse a body that cannot fit before decoding it. With memory available,
/// malformed bytes fall through to extraction and never become a storage hit.
///
/// # Panics
/// Panics if memory pressure is bypassed or the malformed body is trusted.
#[tokio::test(flavor = "multi_thread")]
async fn stored_body_requires_admission_and_valid_encoding() {
    let (_root, storage) = storage();
    let tenant = DataTenantId::new_v7();
    let bytes = b"original";
    let limits = ExtractLimits::default();
    let path = tenant_path::citation_index(
        tenant,
        &Sha256Hex::digest(bytes),
        &profile(MediaFormat::Text, &limits),
    )
    .expect("valid path");
    storage
        .put_object(&path, vec![b'!'; 65_536], ObjectDetail::default())
        .await
        .expect("malformed object stored");
    let memory = ByteLedger::new(131_072);
    let index = Arc::new(CitationIndex::new(memory.clone(), 0));
    let read = || lookup_as(&index, &storage, tenant, bytes, MediaFormat::Text, limits);
    let pressure = memory
        .try_charge(65_537)
        .expect("the body falls one byte short");
    assert!(matches!(read().await, Err(BlockError::Busy { .. })));
    assert_eq!(index.counts(), IndexCounts::default());
    assert_eq!(memory.used(), pressure.bytes());
    drop(pressure);
    let recovered = read().await.expect("recovered").expect("valid original");
    assert!(matches!(recovered, ExtractOutput::Text { text } if text == "original"));
    assert_eq!(index.counts(), counts(1, 0, 0));
    assert_eq!(memory.used(), 0);
}

/// A write that fails after a genuine miss, an unreadable stored object,
/// and an exhausted memory ledger are retryable or busy, publish nothing,
/// and are never an extraction refusal; the same index then succeeds once
/// storage recovers or the memory pressure is released.
///
/// # Panics
/// Panics when a failure is misclassified, leaves an entry, or blocks the
/// recovered lookup.
#[tokio::test(flavor = "multi_thread")]
async fn storage_and_memory_failures_are_retryable_and_publish_nothing() {
    use std::os::unix::fs::PermissionsExt as _;

    let (root, storage, probe) = probed_storage().await;
    let tenant = DataTenantId::new_v7();
    let pdf = sample_pdf();
    let path = tenant_path::citation_index(tenant, &Sha256Hex::digest(&pdf), &pdf_profile())
        .expect("valid path");
    let object = root.path().join(&path.full);

    // The miss reaches its write, which the backend refuses.
    probe.arm_put(&index_prefix(tenant), PutFault::Fail);
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let failed = lookup(&index, &storage, tenant, &pdf).await;
    assert!(
        matches!(failed, Err(BlockError::Retryable { .. })),
        "{failed:?}"
    );
    assert_eq!(probe.puts_under(&index_prefix(tenant)), 1, "the write ran");
    assert!(!object.exists(), "a failed write publishes no index");
    assert_eq!(index.counts(), IndexCounts::default());
    lookup(&index, &storage, tenant, &pdf)
        .await
        .expect("the same index recovers");
    assert_eq!(index.counts(), counts(1, 0, 0));
    assert!(object.is_file());

    // An unreadable stored object fails the read of a new process.
    std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let restarted = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let unreadable = lookup(&restarted, &storage, tenant, &pdf).await;
    std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    assert!(
        matches!(unreadable, Err(BlockError::Retryable { .. })),
        "{unreadable:?}"
    );
    assert_eq!(restarted.counts(), IndexCounts::default());
    lookup(&restarted, &storage, tenant, &pdf)
        .await
        .expect("recovered read");
    assert_eq!(restarted.counts(), counts(0, 1, 0));

    // Memory held elsewhere starves a cold build, which writes nothing; the
    // same index builds once the pressure is released.
    let other = DataTenantId::new_v7();
    let memory = ByteLedger::new(u64::MAX);
    let pressured = Arc::new(CitationIndex::new(memory.clone(), u64::MAX));
    let pressure = memory.try_charge(u64::MAX).expect("all process memory");
    let busy = lookup(&pressured, &storage, other, &pdf).await;
    assert!(matches!(busy, Err(BlockError::Busy { .. })), "{busy:?}");
    assert_eq!(pressured.counts(), IndexCounts::default());
    assert_eq!(probe.puts_under(&index_prefix(other)), 0, "nothing written");
    drop(pressure);
    lookup(&pressured, &storage, other, &pdf)
        .await
        .expect("the same index builds once memory is free");
    assert_eq!(pressured.counts(), counts(1, 0, 0));
    assert_eq!(probe.puts_under(&index_prefix(other)), 1);
}

/// A document the extractor refuses is refused on every lookup and never
/// recorded, so nothing negative persists.
///
/// # Panics
/// Panics when the refusal is recorded or counted as a build.
#[tokio::test(flavor = "multi_thread")]
async fn refused_documents_are_never_recorded() {
    let (root, storage) = storage();
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let tenant = DataTenantId::new_v7();
    let broken = b"%PDF-1.4 truncated";
    for _ in 0..2 {
        let result = lookup_as(
            &index,
            &storage,
            tenant,
            broken,
            MediaFormat::Pdf,
            ExtractLimits::default(),
        )
        .await
        .expect("no infrastructure failure");
        assert!(result.is_err());
    }
    assert_eq!(index.counts(), IndexCounts::default());
    let path = tenant_path::citation_index(tenant, &Sha256Hex::digest(broken), &pdf_profile())
        .expect("valid path");
    assert!(!root.path().join(&path.full).exists());
}

/// Singleton arrays own backing storage even when the encoded payload is tiny.
/// Both cold builds and reloads must back off without publishing a partial entry.
///
/// # Panics
/// Panics if either path bypasses admission, leaks a charge, or cannot recover.
#[tokio::test(flavor = "multi_thread")]
async fn nested_json_requires_memory_on_build_and_reload() {
    let (_root, storage) = storage();
    let tenant = DataTenantId::new_v7();
    let chain = format!("{}0{}", "[".repeat(100), "]".repeat(100));
    let json = format!("[{}]", vec![chain; 40].join(","));
    for expected in [counts(1, 0, 0), counts(0, 1, 0)] {
        let memory = ByteLedger::new(2_000_000);
        let index = Arc::new(CitationIndex::new(memory.clone(), u64::MAX));
        let read = || {
            lookup_as(
                &index,
                &storage,
                tenant,
                json.as_bytes(),
                MediaFormat::Json,
                ExtractLimits::default(),
            )
        };
        let slots = (4000 * 4 * size_of::<serde_json::Value>()) as u64;
        let pressure = memory
            .try_charge(2_000_000 - slots)
            .expect("only array slots fit");
        assert!(matches!(read().await, Err(BlockError::Busy { .. })));
        assert_eq!(memory.used(), pressure.bytes());
        assert_eq!(index.counts(), IndexCounts::default());
        drop(pressure);
        let output = read().await.expect("recovered").expect("valid JSON");
        assert!(matches!(output, ExtractOutput::Json { .. }));
        assert_eq!(index.counts(), expected);
        drop(index);
        assert_eq!(memory.used(), 0);
    }
}
