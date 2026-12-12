//! The Citation Index reuses one canonical extraction per tenant document
//! across lookups, consumers and processes, and never publishes a failure.

use std::sync::{Arc, Barrier};

use tempfile::TempDir;
use vala_verify::blocks::BlockError;
use wyrd_extract::{EXTRACT_VERSION, ExtractError, ExtractLimits, Extraction};
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::DataTenantId;
use wyrd_spec::MediaFormat;
use wyrd_spec::auth::Sha256Hex;
use wyrd_storage::{LocalSigner, StorageHandle, tenant_path};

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

/// The counts `extracted`, `storage_hit`, `memory_hit` as one value.
const fn counts(extracted: u64, storage_hit: u64, memory_hit: u64) -> IndexCounts {
    IndexCounts {
        memory_hit,
        storage_hit,
        extracted,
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

/// Simultaneous misses of one key build once and share its output, and
/// every charge returns once the outputs are dropped.
///
/// # Panics
/// Panics when two builds run, outputs differ, or memory stays charged.
#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_misses_build_once_and_release_their_memory() {
    let (_root, storage) = storage();
    let memory = ByteLedger::new(u64::MAX);
    let index = Arc::new(CitationIndex::new(memory.clone(), 0));
    let tenant = DataTenantId::new_v7();
    let pdf = Arc::new(sample_pdf());
    let start = Arc::new(Barrier::new(2));
    let runtime = tokio::runtime::Handle::current();
    let racers: Vec<_> = (0..2)
        .map(|_| {
            let (index, storage, pdf, start, runtime) = (
                Arc::clone(&index),
                Arc::clone(&storage),
                Arc::clone(&pdf),
                Arc::clone(&start),
                runtime.clone(),
            );
            tokio::task::spawn_blocking(move || {
                start.wait();
                index
                    .output(
                        &storage,
                        &runtime,
                        tenant,
                        &pdf,
                        MediaFormat::Pdf,
                        &ExtractLimits::default(),
                    )
                    .expect("indexed")
                    .expect("extracts")
            })
        })
        .collect();
    let mut outputs = Vec::new();
    for racer in racers {
        outputs.push(racer.await.expect("racer"));
    }
    assert_eq!(outputs[0].output, outputs[1].output);
    // Nothing is retained, so the waiter reads the builder's stored object.
    assert_eq!(index.counts(), counts(1, 1, 0));
    assert!(memory.used() > 0);
    drop(outputs);
    assert_eq!(memory.used(), 0);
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

/// Storage that cannot be written or read is retryable, publishes nothing,
/// and a later lookup succeeds once storage recovers; an exhausted memory
/// ledger is busy the same way; neither is an extraction refusal.
///
/// # Panics
/// Panics when a failure is misclassified, leaves an entry, or blocks the
/// recovered lookup.
#[tokio::test(flavor = "multi_thread")]
async fn storage_and_memory_failures_are_retryable_and_publish_nothing() {
    use std::os::unix::fs::PermissionsExt as _;

    let (root, storage) = storage();
    let tenant = DataTenantId::new_v7();
    let pdf = sample_pdf();
    let path = tenant_path::citation_index(tenant, &Sha256Hex::digest(&pdf), &pdf_profile())
        .expect("valid path");
    let object = root.path().join(&path.full);
    // A file where the index directory belongs fails the write.
    let ancestor = root.path().join(tenant.to_string()).join("citation-index");
    std::fs::create_dir_all(ancestor.parent().expect("tenant dir")).expect("tenant dir");
    std::fs::write(&ancestor, b"x").expect("blocking file");
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let failed = lookup(&index, &storage, tenant, &pdf).await;
    assert!(
        matches!(failed, Err(BlockError::Retryable { .. })),
        "{failed:?}"
    );
    assert_eq!(index.counts(), IndexCounts::default());
    std::fs::remove_file(&ancestor).expect("recovered storage");

    let starved = Arc::new(CitationIndex::new(ByteLedger::new(1), u64::MAX));
    let busy = lookup(&starved, &storage, tenant, &pdf).await;
    assert!(matches!(busy, Err(BlockError::Busy { .. })), "{busy:?}");
    assert!(!object.exists(), "a refused build wrote no index");

    lookup(&index, &storage, tenant, &pdf)
        .await
        .expect("recovered");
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
    let broken = b"%PDF-1.4 truncated".to_vec();
    let runtime = tokio::runtime::Handle::current();
    let (lookup_index, lookup_storage, bytes) =
        (Arc::clone(&index), Arc::clone(&storage), broken.clone());
    let refused = tokio::task::spawn_blocking(move || {
        lookup_index
            .output(
                &lookup_storage,
                &runtime,
                tenant,
                &bytes,
                MediaFormat::Pdf,
                &ExtractLimits::default(),
            )
            .map(|found| found.is_err())
    })
    .await
    .expect("lookup thread")
    .expect("no infrastructure failure");
    assert!(refused);
    assert_eq!(index.counts(), IndexCounts::default());
    let path = tenant_path::citation_index(tenant, &Sha256Hex::digest(&broken), &pdf_profile())
        .expect("valid path");
    assert!(!root.path().join(&path.full).exists());
}
