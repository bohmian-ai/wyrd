//! Uploaded verification Files through the hosted evidence reader, against
//! the in-process server, its object inventory, and the repository Postgres.
//!
//! Each File is uploaded through the shared storage lifecycle, so the reader
//! locates it only through the completed upload record production writes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use arrow::array::AsArray as _;
use axum::http::{Method, StatusCode};
use bifrost_oracle::usage::{UsageEmitter as _, UsageEntry, UsageSummary};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use skald_spec::{MediaFormat, MediaSource};
use uuid::Uuid;
use vala_verify::blocks::{
    ActionExecutor, BlockCall, BlockError, CallInput, CallValue, EvidenceReader, Position,
    ToolCallsOwner,
};
use wyrd_runtime::Permission;
use wyrd_server_outbox::usage::ScribeUsageEmitter;
use wyrd_server_registry::storage::inventory::ObjectInventory;
use wyrd_server_verification::hosted::HostedLimits;
use wyrd_server_verification::hosted::evidence::TenantEvidence;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::AccountingPeriod;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::verifier::Action;
use wyrd_spec::ids::SlotName;
use wyrd_spec::storage::{
    EffectTime, ObjectDetail, ObjectState, StoredObject, StoredObjectKind, StoredObjectPage,
    UploadId,
};
use wyrd_spec::usage::{USAGE_METER_VERSION, UsageReport, UsageSource};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{CallProvenance, Citation, InputDeclaration, Locator};
use wyrd_storage::tenant_path::{self, ValidatedPath};
use wyrd_testing::server_journeys::{
    delete_standalone_file, plan_until, send_uri, upload_file_in, user_jwt,
};
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer};

use crate::pg_hosted_artifacts::{Registered, user};
use crate::pg_verification_routes::upload_file;

/// An in-process server and an editor's access token for uploading Files.
struct Uploads {
    /// The server; dropping it stops the server.
    server: WyrdTestServer,
    /// The editor's access token.
    jwt: String,
}

impl Uploads {
    /// Start the server and bootstrap the uploading editor.
    ///
    /// # Panics
    /// Panics when the server or bootstrap fails.
    async fn start() -> Self {
        let server = WyrdTestServer::start_in_process()
            .await
            .expect("test server starts");
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("hosted-file-writer", &["editor"])
            .await
            .expect("writer bootstraps")
        else {
            panic!("user bootstrap returned a non-user principal");
        };
        Self { server, jwt }
    }

    /// Upload `bytes` as a File and return their digest.
    ///
    /// # Panics
    /// Panics when the upload fails.
    async fn put(&self, bytes: &[u8]) -> Sha256Hex {
        upload_file(&self.server, &self.jwt, bytes).await;
        Sha256Hex::digest(bytes)
    }

    /// Evidence read by a tenant caller with no grants, citing what it
    /// admits.
    fn reader(&self) -> TenantEvidence {
        TenantEvidence::new(
            self.server.state().verification_state().clone(),
            user(self.server.data_tenant_id(), []),
            HostedLimits::default(),
            wyrd_runtime::resources::ByteLedger::new(u64::MAX),
            wyrd_server_verification::hosted::index::CitationIndex::unbounded(),
        )
    }
}

/// A file declaration.
fn file(sha256: Sha256Hex, size_bytes: u64, format: MediaFormat) -> InputDeclaration {
    InputDeclaration::File {
        sha256,
        size_bytes,
        format,
        filename: None,
    }
}

/// The exact uploaded File reads. A declaration with no completed upload
/// record — another length or digest — is not ready yet; another format,
/// a size over the limit, and a non-file declaration are terminal.
///
/// # Panics
/// Panics when a mismatched read succeeds or is classified otherwise.
#[tokio::test(flavor = "current_thread")]
async fn evidence_reads_only_matching_files() {
    let uploads = Uploads::start().await;
    let sha256 = uploads.put(b"%PDF-1.5 body").await;
    let evidence = uploads.reader();
    let (bytes, format) = evidence
        .read(&file(sha256, 13, MediaFormat::Pdf))
        .await
        .expect("the uploaded file reads");
    assert_eq!(
        (bytes.bytes.as_slice(), format),
        (&b"%PDF-1.5 body"[..], MediaFormat::Pdf)
    );

    for declaration in [
        file(sha256, 12, MediaFormat::Pdf),
        file(Sha256Hex::digest(b"other"), 13, MediaFormat::Pdf),
    ] {
        let error = evidence.read(&declaration).await.expect_err("not ready");
        assert!(matches!(error, BlockError::Retryable { .. }), "{error}");
    }
    for declaration in [
        file(sha256, 13, MediaFormat::Png),
        file(sha256, 21 * 1024 * 1024, MediaFormat::Pdf),
        InputDeclaration::Json {
            value: serde_json::json!(1),
        },
    ] {
        let error = evidence.read(&declaration).await.expect_err("refused");
        assert!(matches!(error, BlockError::Terminal { .. }), "{error}");
    }
    uploads
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// A stored body whose digest differs from its completed record is refused.
///
/// # Panics
/// Panics when the tampered body reads.
#[tokio::test(flavor = "current_thread")]
async fn evidence_refuses_tampered_body() {
    let uploads = Uploads::start().await;
    let stored = upload_file(&uploads.server, &uploads.jwt, b"hello").await;
    let sha256 = Sha256Hex::digest(b"hello");
    let state = uploads.server.state();
    state
        .storage
        .put_object(
            &wyrd_storage::tenant_path::validate_evidence(&stored, uploads.server.data_tenant_id())
                .expect("the recorded File location validates"),
            b"jello".to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("tamper");
    let error = uploads
        .reader()
        .read(&file(sha256, 5, MediaFormat::Text))
        .await
        .expect_err("digest mismatch");
    assert!(error.to_string().contains("digest"), "{error}");
    uploads
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// Native media is base64 with the format's MIME type and comes with a
/// guard holding the process memory of its encoding until it drops; the read
/// bytes are charged only until they are encoded, and no provider-shaped
/// copies are promised. Memory short of the read bytes and their encoding
/// refuses before anything is held, and non-native formats are refused.
///
/// # Panics
/// Panics when media binding or its charge differs.
#[tokio::test(flavor = "current_thread")]
async fn evidence_binds_native_media_only() {
    let uploads = Uploads::start().await;
    let pdf = uploads.put(b"%PDF-1.5").await;
    let csv = uploads.put(b"a,b").await;
    let memory = wyrd_runtime::resources::ByteLedger::new(u64::MAX);
    let evidence = TenantEvidence::new(
        uploads.server.state().verification_state().clone(),
        user(uploads.server.data_tenant_id(), []),
        HostedLimits::default(),
        memory.clone(),
        wyrd_server_verification::hosted::index::CitationIndex::unbounded(),
    );
    let (media, charge) = evidence
        .media(&file(pdf, 8, MediaFormat::Pdf))
        .await
        .expect("pdf is native");
    assert_eq!(
        media.source,
        MediaSource::Base64 {
            mime_type: "application/pdf".to_owned(),
            data: "JVBERi0xLjU=".to_owned(),
        }
    );
    assert_eq!(
        memory.used(),
        12,
        "the returned guard holds the encoding the media retains, nothing more"
    );
    drop(charge);
    assert_eq!(memory.used(), 0, "dropping the guard returns the charge");
    let short = wyrd_runtime::resources::ByteLedger::new(8 + 12 - 1);
    let refusing = TenantEvidence::new(
        uploads.server.state().verification_state().clone(),
        user(uploads.server.data_tenant_id(), []),
        HostedLimits::default(),
        short.clone(),
        wyrd_server_verification::hosted::index::CitationIndex::unbounded(),
    );
    assert!(
        matches!(
            refusing.media(&file(pdf, 8, MediaFormat::Pdf)).await,
            Err(BlockError::Busy { .. })
        ),
        "memory short of the read bytes and their encoding refuses before encoding"
    );
    assert_eq!(short.used(), 0, "a refusal holds nothing");
    assert!(
        evidence
            .media(&file(csv, 3, MediaFormat::Csv))
            .await
            .is_err()
    );
    uploads
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// `extract` reads `from` evidence and returns the locked shape with
/// extractor provenance; non-evidence `from` is refused.
///
/// # Panics
/// Panics when the output or provenance differs.
#[tokio::test(flavor = "current_thread")]
async fn extract_action_returns_locked_shape() {
    let uploads = Uploads::start().await;
    let sha256 = uploads.put(b"a,b\n1,2").await;
    let evidence = uploads.reader();
    let id = TaskId::new("pull").expect("task id");
    let block: Action =
        serde_json::from_value(serde_json::json!({"kind": "extract", "from": "inputs.sheet"}))
            .expect("extract action");
    let call = |value| BlockCall {
        id: &id,
        position: Position::Step,
        block: &block,
        inputs: BTreeMap::from([(
            "from".to_owned(),
            CallInput {
                value,
                sources: BTreeSet::new(),
            },
        )]),
        workspace: BTreeMap::new(),
        deadline: tokio::time::Instant::now(),
        attempt: 1,
        item_index: None,
        iteration_index: None,
        tool_calls: ToolCallsOwner::default().handle(),
    };
    let output = ActionExecutor::execute(
        &evidence,
        call(CallValue::Evidence(file(sha256, 7, MediaFormat::Csv))),
    )
    .await
    .expect("csv extracts");
    assert_eq!(
        output.output,
        serde_json::json!({"format": "csv", "rows": [["a", "b"], ["1", "2"]]})
    );
    assert_eq!(
        output.provenance,
        Some(CallProvenance::Extract {
            version: wyrd_extract::EXTRACT_VERSION.to_owned()
        })
    );
    assert!(
        ActionExecutor::execute(
            &evidence,
            call(CallValue::Json(serde_json::json!(1).into()))
        )
        .await
        .is_err()
    );
    uploads
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// Every supported input format accepts a whole-source citation and its own
/// existing locations, and rejects, by slot name, a location its pinned
/// evidence lacks: lines outside the original bytes, or zero or reversed,
/// pages and slides it does not have, a region on a missing page, absent or
/// misescaped JSON pointers, and any precise location in a format with no
/// extraction or UTF-8 text, such as an archive or a legacy Office binary.
/// Inline JSON is located through its pretty-printed lines, an uploaded JSON
/// file through its own. A citation of an unpinned slot is rejected too, and
/// classification never stops at the first rejection.
///
/// # Panics
/// Panics when a valid citation is rejected or an invalid one accepted.
#[tokio::test(flavor = "current_thread")]
async fn citations_must_locate_pinned_evidence() {
    let uploads = Uploads::start().await;
    let sample = |name: &str| {
        std::fs::read(format!(
            "{}/../../../fixtures/cards/verifier_building_blocks/samples/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture")
    };
    let archive = {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .start_file("policy.txt", zip::write::SimpleFileOptions::default())
            .expect("member");
        std::io::Write::write_all(&mut writer, b"refunds within 30 days\n").expect("member");
        writer.finish().expect("zip").into_inner()
    };
    let ole = |kind: &[u8]| [&b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\x00\x00"[..], kind].concat();
    let lines = |start, end| Locator::Lines { start, end };
    let pointer = |pointer: &str| Locator::JsonPointer(pointer.to_owned());
    let page = Locator::Page;
    let region = |page| Locator::Region {
        page,
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
    };
    let media = [
        (
            "deck",
            sample("sample.pdf"),
            MediaFormat::Pdf,
            vec![page(1), region(1), lines(32, 32)],
            vec![page(2), region(2), lines(33, 33), Locator::Slide(1)],
        ),
        (
            "slides",
            sample("sample.pptx"),
            MediaFormat::Pptx,
            vec![Locator::Slide(1)],
            vec![Locator::Slide(9), page(1)],
        ),
        (
            "memo",
            sample("sample.docx"),
            MediaFormat::Docx,
            vec![pointer("/blocks/0/text")],
            vec![pointer("/format"), pointer("/blocks/99"), page(1)],
        ),
        (
            "sheet",
            sample("sample.xlsx"),
            MediaFormat::Xlsx,
            vec![pointer("/sheets/0")],
            vec![pointer("/sheets/9"), Locator::Slide(1)],
        ),
        (
            "notes",
            b"alpha\nbeta\ngamma".to_vec(),
            MediaFormat::Text,
            vec![lines(2, 3)],
            vec![lines(3, 4), lines(0, 1), lines(3, 2), page(1)],
        ),
        (
            "readme",
            b"# Title\n\nbody".to_vec(),
            MediaFormat::Markdown,
            vec![lines(1, 3)],
            vec![lines(4, 4), lines(0, 0), lines(2, 1), pointer("")],
        ),
        (
            "page",
            b"<p>a</p>\n<p>b</p>".to_vec(),
            MediaFormat::Html,
            vec![lines(2, 2)],
            vec![lines(3, 3), lines(0, 2), lines(2, 1), Locator::Slide(1)],
        ),
        (
            "table",
            sample("sample.csv"),
            MediaFormat::Csv,
            vec![lines(1, 2)],
            vec![lines(3, 3), lines(0, 1), lines(2, 1), page(1)],
        ),
        (
            "record",
            sample("sample.json"),
            MediaFormat::Json,
            vec![pointer("/nested/1"), lines(1, 1)],
            vec![pointer("/nested/2"), lines(2, 2), page(1)],
        ),
        (
            "photo",
            b"\x89PNG\r\n\x1a\nimage".to_vec(),
            MediaFormat::Png,
            vec![page(1), region(1)],
            vec![page(2), region(2)],
        ),
        (
            "jpeg",
            b"\xFF\xD8\xFFimage".to_vec(),
            MediaFormat::Jpeg,
            vec![page(1)],
            vec![page(2), region(2)],
        ),
        (
            "gif",
            b"GIF89aimage".to_vec(),
            MediaFormat::Gif,
            vec![page(1)],
            vec![page(2), region(2)],
        ),
        (
            "webp",
            b"RIFF\x04\x00\x00\x00WEBPimage".to_vec(),
            MediaFormat::Webp,
            vec![page(1)],
            vec![page(2), region(2)],
        ),
        (
            "legacy_doc",
            ole(b"doc"),
            MediaFormat::Doc,
            vec![],
            vec![lines(1, 1), page(1)],
        ),
        (
            "legacy_xls",
            ole(b"xls"),
            MediaFormat::Xls,
            vec![],
            vec![lines(1, 1), pointer("")],
        ),
        (
            "legacy_ppt",
            ole(b"ppt"),
            MediaFormat::Ppt,
            vec![],
            vec![lines(1, 1), Locator::Slide(1)],
        ),
        (
            "bundle",
            archive,
            MediaFormat::Zip,
            vec![],
            vec![lines(1, 1), pointer("/policy.txt"), page(1)],
        ),
        (
            "tarball",
            b"\x1F\x8B\x08\x00tarball".to_vec(),
            MediaFormat::TarGz,
            vec![],
            vec![lines(1, 1), page(1)],
        ),
    ];
    let json = [
        (
            "scalar",
            serde_json::json!(30),
            vec![pointer(""), lines(1, 1)],
            vec![pointer("/x"), lines(2, 2)],
        ),
        (
            "multiline",
            serde_json::json!("a\nb"),
            vec![pointer("")],
            vec![lines(2, 2), pointer("/0")],
        ),
        (
            "object",
            serde_json::json!({"rows": [{"days": 30}], "a/b": 1}),
            vec![
                pointer("/rows/0/days"),
                pointer("/rows/0"),
                pointer("/a~1b"),
                lines(2, 3),
            ],
            vec![
                pointer("/rows/1"),
                pointer("/ro"),
                pointer("/a/b"),
                pointer("/a~2b"),
                lines(0, 1),
                lines(3, 2),
                lines(99, 99),
            ],
        ),
        (
            "array",
            serde_json::json!([1, []]),
            vec![pointer("/1"), lines(1, 4)],
            vec![pointer("/2"), pointer("/1/0")],
        ),
        (
            "nothing",
            serde_json::json!(null),
            vec![pointer("")],
            vec![pointer("/x"), lines(2, 2)],
        ),
        (
            "blanks",
            serde_json::json!({"s": "", "o": {}, "l": []}),
            vec![pointer("/s"), pointer("/o"), pointer("/l")],
            vec![pointer("/o/x"), pointer("/l/0")],
        ),
    ];
    let mut slots = BTreeMap::new();
    // Each slot's rejected and accepted citations alternate, so a reader
    // stopping at the first rejection, or rejecting everything, fails.
    let mut cases: Vec<(Citation, bool)> = Vec::new();
    let mut expect = |slot: &str, accepted: Vec<Locator>, rejected: Vec<Locator>| {
        let cite = |locator| Citation {
            slot: SlotName::new(slot).expect("slot"),
            locator,
            quote: None,
        };
        let accepted = std::iter::once(None).chain(accepted.into_iter().map(Some));
        let mut rejected = rejected.into_iter().map(Some);
        for locator in accepted {
            if let Some(bad) = rejected.next() {
                cases.push((cite(bad), false));
            }
            cases.push((cite(locator), true));
        }
        cases.extend(rejected.map(|bad| (cite(bad), false)));
    };
    for (slot, bytes, format, accepted, rejected) in media {
        let sha256 = uploads.put(&bytes).await;
        slots.insert(
            SlotName::new(slot).expect("slot"),
            file(sha256, bytes.len() as u64, format),
        );
        expect(slot, accepted, rejected);
    }
    for (slot, value, accepted, rejected) in json {
        slots.insert(
            SlotName::new(slot).expect("slot"),
            InputDeclaration::Json { value },
        );
        expect(slot, accepted, rejected);
    }
    cases.push((
        Citation {
            slot: SlotName::new("ghost").expect("slot"),
            locator: Some(page(1)),
            quote: None,
        },
        false,
    ));
    cases.push((
        Citation {
            slot: SlotName::new("ghost").expect("slot"),
            locator: None,
            quote: None,
        },
        false,
    ));
    let evidence = uploads.reader();
    let slots = std::sync::Arc::new(slots);
    evidence
        .admit(&BTreeMap::new(), &slots)
        .await
        .expect("the slots are admitted");

    let reasons = evidence
        .validate(
            &cases
                .iter()
                .map(|(citation, _)| citation)
                .collect::<Vec<_>>(),
        )
        .await
        .expect("every citation is classified");

    assert_eq!(
        reasons.len(),
        cases.len(),
        "one classification per citation"
    );
    for ((citation, valid), reason) in cases.iter().zip(&reasons) {
        match reason {
            None => assert!(*valid, "{citation:?} was accepted"),
            Some(reason) => {
                assert!(!*valid, "{citation:?} was rejected: {reason}");
                assert!(
                    reason.starts_with(&format!("slot {}", citation.slot)),
                    "{citation:?}: {reason}"
                );
            }
        }
    }
    uploads
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// A quote is accepted only when it occurs once in the text cited. An
/// uploaded text File's sentence is quoted across the whole source and
/// within a line range; a line the File repeats is rejected wherever both
/// copies are cited and accepted on one of its lines. In inline JSON a
/// quote starting twice in its leaf, overlapping itself, is repeated too.
///
/// # Panics
/// Panics when a unique quote is rejected or a repeated one accepted.
#[tokio::test(flavor = "current_thread")]
async fn quotes_must_occur_once_in_pinned_evidence() {
    let uploads = Uploads::start().await;
    let notes = b"Unique sentence.\nRepeated line.\nRepeated line.\n";
    let sha256 = uploads.put(notes).await;
    let slots = std::sync::Arc::new(BTreeMap::from([
        (
            SlotName::new("notes").expect("slot"),
            file(sha256, notes.len() as u64, MediaFormat::Text),
        ),
        (
            SlotName::new("fruit").expect("slot"),
            InputDeclaration::Json {
                value: serde_json::json!({"text": "banana"}),
            },
        ),
    ]));
    let lines = |start, end| Some(Locator::Lines { start, end });
    let text = || Some(Locator::JsonPointer("/text".to_owned()));
    let cases = [
        ("notes", None, "Unique sentence.", None),
        ("notes", lines(1, 1), "Unique sentence.", None),
        (
            "notes",
            lines(1, 2),
            "Unique sentence.\nRepeated line.",
            None,
        ),
        ("notes", lines(2, 2), "Repeated line.", None),
        ("notes", None, "Repeated line.", Some("more than once")),
        (
            "notes",
            lines(2, 3),
            "Repeated line.",
            Some("more than once"),
        ),
        ("notes", lines(1, 1), "Repeated line.", Some("is not at")),
        ("fruit", text(), "ban", None),
        ("fruit", text(), "ana", Some("more than once")),
    ];
    let citations: Vec<Citation> = cases
        .iter()
        .map(|(slot, locator, quote, _)| Citation {
            slot: SlotName::new(*slot).expect("slot"),
            locator: locator.clone(),
            quote: Some((*quote).to_owned()),
        })
        .collect();
    let evidence = uploads.reader();
    evidence
        .admit(&BTreeMap::new(), &slots)
        .await
        .expect("the slots are admitted");

    let reasons = evidence
        .validate(&citations.iter().collect::<Vec<_>>())
        .await
        .expect("every citation is classified");

    assert_eq!(reasons.len(), cases.len());
    for ((citation, reason), (.., expected)) in citations.iter().zip(&reasons).zip(&cases) {
        match (reason, expected) {
            (None, None) => {}
            (Some(reason), Some(expected)) => {
                assert!(reason.contains(expected), "{citation:?}: {reason}");
            }
            _ => panic!("{citation:?} was classified {reason:?}"),
        }
    }
    uploads
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// One gibibyte.
const GIB: u64 = 1024 * 1024 * 1024;

/// Records that a File of `size` bytes in `tenant` was stored at `at`, as its
/// storage writer does, and returns its path.
///
/// # Panics
/// Panics when the inventory does not acknowledge the fact.
async fn stored_at(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    size: u64,
    at: DateTime<Utc>,
) -> ValidatedPath {
    let path = tenant_path::evidence(
        tenant,
        &Sha256Hex::digest(b"recorded"),
        &UploadId::from_uuid(Uuid::now_v7()),
    );
    let detail = ObjectDetail {
        time: EffectTime::At(at),
        ..ObjectDetail::default()
    };
    server
        .record_object_for_test(&path, ObjectState::Completed, size, detail)
        .await
        .expect("the File records");
    path
}

/// GET `uri` of the fixture tenant as `jwt`.
///
/// # Panics
/// Panics when the request does not respond with JSON.
async fn get(server: &WyrdTestServer, jwt: &str, uri: &str) -> (StatusCode, Value) {
    let uri = format!("/v1/tenants/test-tenant-1/{uri}");
    send_uri(server, jwt, Method::GET, &uri, None).await
}

/// One page of at most `limit` stored objects after `cursor`, as `jwt`.
///
/// # Panics
/// Panics when the listing is refused or malformed.
async fn page(
    server: &WyrdTestServer,
    jwt: &str,
    limit: usize,
    cursor: Option<&str>,
) -> StoredObjectPage {
    let cursor = cursor.map_or_else(String::new, |cursor| format!("&cursor={cursor}"));
    let (status, body) = get(
        server,
        jwt,
        &format!("storage/objects?limit={limit}{cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_value(body).expect("a listing page")
}

/// Every stored object `jwt` may see, read `limit` at a time.
///
/// # Panics
/// Panics when a page is refused, exceeds `limit`, or the listing never ends.
async fn listed(server: &WyrdTestServer, jwt: &str, limit: usize) -> Vec<StoredObject> {
    let mut objects = Vec::new();
    let mut cursor = None;
    for _ in 0..200 {
        let read = page(server, jwt, limit, cursor.as_deref()).await;
        assert!(read.items.len() <= limit);
        objects.extend(read.items);
        cursor = read.next_cursor;
        if cursor.is_none() {
            return objects;
        }
    }
    panic!("the listing never ends");
}

/// The upload ids of `objects`' Files.
fn files(objects: &[StoredObject]) -> BTreeSet<String> {
    objects
        .iter()
        .filter_map(|object| match &object.kind {
            StoredObjectKind::File { upload_id, .. } => Some(upload_id.to_string()),
            _ => None,
        })
        .collect()
}

/// The upload id `path` ends in.
///
/// # Panics
/// Panics when the path has no segments.
fn upload_of(path: &str) -> String {
    path.rsplit('/').next().expect("an upload id").to_owned()
}

/// The number of rows and the names of the owners of `objects`' Cards.
fn owners(objects: &[StoredObject]) -> (usize, BTreeSet<String>) {
    let named: Vec<_> = objects
        .iter()
        .filter_map(|object| match &object.kind {
            StoredObjectKind::CardFile { owner, .. }
            | StoredObjectKind::CardDefinition { owner } => owner.as_ref(),
            StoredObjectKind::File { .. } => None,
        })
        .map(|owner| owner.name.to_string())
        .collect();
    (named.len(), named.into_iter().collect())
}

/// With more than 100 stored objects, each page holds only what its caller
/// may see, decided before the page is cut: Files for a grant naming
/// `storage:delete`, Card items for Card read within its scope, never a
/// deleted object, a deleted Card's, or another workspace's. A page of one
/// and a page of 100 each cost one inventory query and one Card read, and the
/// inventory query reads no partition older than its page.
///
/// # Panics
/// Panics when a page shows, omits or repeats an object it should not, or
/// costs more reads.
#[tokio::test(flavor = "multi_thread")]
async fn stored_objects_are_scoped_and_eligible_before_they_are_paged() {
    let capture = StatementCapture::installed(&["list_objects"]);
    let registered = Registered::start().await;
    let server = &registered.server;
    let tenant = server.data_tenant_id();
    let plot = registered.plot().await;
    let now = Utc::now();
    let mut expected = BTreeSet::new();
    // Every other File is already deleted, so a page cut before eligibility
    // was decided would come back half empty.
    for n in 0..240 {
        // Three share each instant, so a page ends inside a tie.
        let path = stored_at(server, tenant, 1, now - TimeDelta::minutes(10 + n / 6)).await;
        if n % 2 == 0 {
            expected.insert(upload_of(&path.full));
        } else {
            server
                .record_object_for_test(&path, ObjectState::Deleted, 0, ObjectDetail::default())
                .await
                .expect("the deletion records");
        }
    }
    // Older than the first page reads, with empty spans between, in a
    // workspace a year old.
    sqlx::query(
        "UPDATE wyrd.auth_service_accounts SET created_at = created_at - interval '1 year' \
          WHERE data_tenant_id = $1 AND principal_kind = 'system'",
    )
    .bind(tenant.as_uuid())
    .execute(
        &server
            .pg_fixture()
            .superuser_pool()
            .expect("a superuser pool"),
    )
    .await
    .expect("the workspace is a year old");
    let old = stored_at(server, tenant, 1, now - TimeDelta::days(100)).await;
    expected.insert(upload_of(&old.full));
    let other = server
        .seed_tenant("stored-objects-other")
        .await
        .expect("tenant seeds");
    stored_at(server, other, 1, now - TimeDelta::minutes(5)).await;
    server
        .flush_bifrost()
        .await
        .expect("the inventory publishes");

    let scoped = |name: &str| {
        json!([{ "resource": "cards", "action": "read",
                 "scope": { "card": { "family": { "kind": "Artifact", "name": name } } } }])
    };
    for (role, operations) in [
        ("file_deleter", json!([Permission::storage_delete()])),
        ("file_runner", json!([Permission::verifier_run_any()])),
        ("plot_reader", scoped("hosted-plot")),
        ("absent_reader", scoped("never-registered")),
    ] {
        server
            .seed_role(role, operations.as_array().expect("operations"))
            .await
            .expect("role seeds");
    }
    let both = user_jwt(server, "objects-both", &["admin", "file_deleter"]).await;
    let deleter = user_jwt(server, "objects-deleter", &["file_deleter"]).await;
    let wildcard = user_jwt(server, "objects-wildcard", &["admin"]).await;
    let plots = user_jwt(server, "objects-plots", &["plot_reader"]).await;
    let absent = user_jwt(server, "objects-absent", &["absent_reader"]).await;
    let runner = user_jwt(server, "objects-runner", &["file_runner"]).await;

    let first = page(server, &both, 100, None).await;
    assert_eq!(
        first.items.len(),
        100,
        "eligibility is decided before paging"
    );
    assert!(first.files_included);
    assert!(first.capacity_pending_until.is_some());
    let all = listed(server, &both, 100).await;
    assert_eq!(files(&all), expected);
    let (card_rows, names) = owners(&all);
    assert_eq!(
        names,
        BTreeSet::from(["hosted-evidence".to_owned(), "hosted-plot".to_owned()])
    );
    assert_eq!(
        all.len(),
        expected.len() + card_rows,
        "an object is listed once, and every Card item names its Card"
    );
    assert!(all.is_sorted_by(|a, b| a.recorded_at >= b.recorded_at));
    let paths = |objects: &[StoredObject]| -> Vec<_> {
        objects
            .iter()
            .map(|object| (object.recorded_at, object.kind.clone()))
            .collect()
    };
    assert_eq!(
        paths(&listed(server, &both, 7).await),
        paths(&all),
        "the page size never changes what is listed"
    );

    let only_files = listed(server, &deleter, 100).await;
    assert_eq!(files(&only_files), expected);
    assert_eq!(
        only_files.len(),
        expected.len(),
        "no Card read lists no Card item"
    );
    let wild = page(server, &wildcard, 100, None).await;
    assert!(
        !wild.files_included,
        "a wildcard never names storage:delete"
    );
    assert_eq!(wild.items.len(), card_rows);
    assert_eq!(owners(&wild.items).0, card_rows);
    let plotted = page(server, &plots, 100, None).await;
    assert_eq!(
        owners(&plotted.items),
        (2, BTreeSet::from(["hosted-plot".to_owned()])),
        "a scoped reader sees its Card's file and definition"
    );
    assert!(page(server, &absent, 100, None).await.items.is_empty());
    let (status, body) = get(server, &runner, "storage/objects").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    for query in ["limit=0", "limit=101", "cursor=forged"] {
        let (status, body) = get(server, &both, &format!("storage/objects?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    for jwt in [&both, &plots] {
        for limit in [1, 100] {
            let _ = (capture.take(), capture.take_submissions());
            let read = page(server, jwt, limit, None).await;
            assert!(!read.items.is_empty());
            let owners = capture.take_touching(&["wyrd.cards"]);
            assert_eq!(
                (capture.take_submissions(), owners.len()),
                (1, 1),
                "a page of {limit} costs one inventory query and one Card read: {owners:#?}"
            );
        }
    }

    let uid = plot.uid.as_ref().expect("a registered Card has a UID");
    let (status, body) = send_uri(
        server,
        &wildcard,
        Method::DELETE,
        &format!("/v1/tenants/test-tenant-1/cards/by-uid/Artifact/{uid}"),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    server
        .flush_bifrost()
        .await
        .expect("the inventory publishes");
    let remaining = listed(server, &both, 100).await;
    assert_eq!(
        owners(&remaining),
        (
            card_rows - 2,
            BTreeSet::from(["hosted-evidence".to_owned()])
        ),
        "a deleted Card's items are gone"
    );

    let plan = ObjectInventory::new(server.state().registry())
        .explain_stored_files(tenant, now - TimeDelta::days(90))
        .await
        .expect("the page explains");
    let plan: Vec<_> = plan
        .iter()
        .flat_map(|batch| {
            let texts = batch.column_by_name("plan").expect("a plan column");
            let texts = texts.as_string::<i32>().clone();
            (0..batch.num_rows()).map(move |row| texts.value(row).to_owned())
        })
        .collect();
    let plan = plan.join("\n");
    let scan = plan
        .lines()
        .find(|line| line.contains("DataSourceExec") && line.contains("= completed"))
        .unwrap_or_else(|| panic!("the page scans completions: {plan}"));
    let published = server
        .published_hot_files_for_test(tenant, "bifrost.storage", "objects")
        .await
        .expect("published files read");
    assert!(published.len() > 1, "newer partitions exist to skip");
    assert!(
        scan.contains("files_opened=1,") && scan.contains("output_rows=1,"),
        "a page opens only its own span's partitions: {scan}"
    );

    registered
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// A Card file the inventory lacks, which the storage measurement finds and
/// records without its Card, is listed under that Card like any other: for an
/// unrestricted reader, for one scoped to the Card, and no longer once the
/// Card is deleted.
///
/// # Panics
/// Panics when the measurement restores no record, or a listing is refused or
/// misattributes the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_file_the_measurement_restored_is_listed_with_its_card() {
    let registered = Registered::start().await;
    let server = &registered.server;
    let plot = registered.plot().await;
    let uid = plot.uid.as_ref().expect("a registered Card has a UID");
    server
        .seed_role(
            "plot_reader",
            json!([{ "resource": "cards", "action": "read",
                     "scope": { "card": { "family": {
                         "kind": "Artifact", "name": "hosted-plot" } } } }])
            .as_array()
            .expect("operations"),
        )
        .await
        .expect("role seeds");
    let admin = user_jwt(server, "restored-admin", &["admin"]).await;
    let reader = user_jwt(server, "restored-reader", &["plot_reader"]).await;
    let restored = tenant_path::build(server.data_tenant_id(), uid.as_str(), "lost/restored.txt");
    let full = server
        .local_storage_root()
        .expect("local storage")
        .join(&restored);
    std::fs::create_dir_all(full.parent().expect("a parent")).expect("directory creates");
    std::fs::write(&full, b"restored").expect("the Card file writes");
    let shown = |objects: &[StoredObject]| {
        objects
            .iter()
            .filter_map(|object| match &object.kind {
                StoredObjectKind::CardFile { path, owner } if path == "lost/restored.txt" => {
                    Some((object.size_bytes, owner.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    server
        .flush_bifrost()
        .await
        .expect("the inventory publishes");
    assert!(shown(&listed(server, &admin, 100).await).is_empty());

    server.project_usage().await.expect("storage is measured");
    for jwt in [&admin, &reader] {
        assert_eq!(
            shown(&listed(server, jwt, 100).await),
            [(8, Some(plot.clone()))]
        );
    }

    let (status, body) = send_uri(
        server,
        &admin,
        Method::DELETE,
        &format!("/v1/tenants/test-tenant-1/cards/by-uid/Artifact/{uid}"),
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    server
        .flush_bifrost()
        .await
        .expect("the inventory publishes");
    let remaining = listed(server, &admin, 100).await;
    assert!(shown(&remaining).is_empty(), "its Card is gone");
    assert_eq!(
        owners(&remaining).1,
        BTreeSet::from(["hosted-evidence".to_owned()])
    );

    registered
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// The fixture tenant's daily usage over `[from, to)`, as `jwt`.
///
/// # Panics
/// Panics when the report is refused or malformed.
async fn usage(
    server: &WyrdTestServer,
    jwt: &str,
    (from, to): (DateTime<Utc>, DateTime<Utc>),
) -> UsageReport {
    let instant = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let uri = format!(
        "usage?from={}&to={}&granularity=day",
        instant(from),
        instant(to)
    );
    let (status, body) = get(server, jwt, &uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_value(body).expect("a usage report")
}

/// Schedules $5 a month and $0.50 a GiB accepted, in force since before
/// `month`, and records that `month` accepted 30 GiB.
///
/// # Panics
/// Panics when the pricing or the usage is not recorded.
async fn accept_thirty_gib(server: &WyrdTestServer, month: DateTime<Utc>) {
    let tenant = server.data_tenant_id();
    let pricing = serde_json::from_value(json!({
        "schema_version": "1",
        "spec": {
            "currency": "USD",
            "base_fee": "5",
            "bifrost_ingress": {
                "included_bytes": 0,
                "overage": { "amount": "0.5", "per_bytes": GIB },
            },
        },
    }))
    .expect("the pricing decodes");
    let operator = server.operator_pool();
    let mut conn = operator
        .begin_platform_audited()
        .await
        .expect("an operator connection opens");
    wyrd_sql::queries::tenant_policies::put_usage_pricing(&mut conn, tenant, &pricing)
        .await
        .expect("the operator schedules pricing");
    conn.commit().await.expect("the pricing commits");
    server
        .backdate_usage_pricing_for_test(tenant, 3)
        .await
        .expect("the pricing takes effect");
    sqlx::query("UPDATE vala.usage_accounting SET accounting_start = $1")
        .bind(month)
        .execute(operator.pool())
        .await
        .expect("accounting began with the month");
    let accepted = UsageSummary {
        meter_version: USAGE_METER_VERSION,
        entries: vec![UsageEntry {
            accepted_at_micros: (month + TimeDelta::days(3)).timestamp_micros(),
            source: UsageSource::CustomData,
            bytes: 30 * GIB,
            rows: 1,
            objects: 0,
        }],
    };
    ScribeUsageEmitter::new(std::sync::Arc::clone(
        server.state().bifrost.scribe_outbox(),
    ))
    .emit(tenant, Uuid::now_v7(), &accepted)
    .await
    .expect("the accepted bytes record");
}

/// A workspace holding 10 GiB over a 9 GiB `reject` limit frees 2 GiB. The
/// listing names the File, refused attempts on a bound, foreign or stale
/// upload or by a caller without `storage:delete` remove nothing, and the
/// deletion is accepted while new storage is still refused. Capacity keeps
/// reading 10 GiB, measured before the deletion the listing reports, until
/// the next measurement reads 8 GiB and storage is admitted again. Last
/// month's 30 GiB accepted and $20 estimate never change.
///
/// # Panics
/// Panics when a refusal removes data, capacity changes before it is
/// measured, or billing history changes at all.
#[tokio::test(flavor = "multi_thread")]
async fn freeing_a_file_over_quota_lowers_measured_capacity_and_no_history() {
    let registered = Registered::start().await;
    let server = &registered.server;
    let tenant = server.data_tenant_id();
    let root = server
        .local_storage_root()
        .expect("local storage")
        .to_owned();
    let period = AccountingPeriod::CalendarMonthUtc;
    let (this_month, _) = period.bounds(Utc::now()).expect("this month");
    let month = period
        .bounds(this_month - TimeDelta::hours(1))
        .expect("last month");
    accept_thirty_gib(server, month.0).await;
    server
        .seed_role("file_deleter", &[Permission::storage_delete()])
        .await
        .expect("role seeds");
    let admin = user_jwt(server, "over-quota-admin", &["admin", "file_deleter"]).await;
    let second = user_jwt(server, "over-quota-second", &["admin", "file_deleter"]).await;
    let wildcard = user_jwt(server, "over-quota-wildcard", &["admin"]).await;
    let editor = user_jwt(server, "over-quota-editor", &["editor"]).await;

    // Real sparse files, so the measurement's own listing finds each one.
    let sparse = |root: &Path, path: &str, size: u64| {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().expect("a parent")).expect("directory creates");
        std::fs::File::create(&full)
            .and_then(|file| file.set_len(size))
            .expect("the sparse File writes");
    };
    let stale = upload_file(server, &editor, b"deleted by another admin").await;
    let (status, body) = delete_standalone_file(server, &second, &upload_of(&stale)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    server
        .flush_bifrost()
        .await
        .expect("the inventory publishes");
    let held: u64 = listed(server, &admin, 100)
        .await
        .iter()
        .map(|object| object.size_bytes)
        .sum();
    let mut paths = Vec::new();
    for size in [2 * GIB, 8 * GIB - held] {
        let path = stored_at(server, tenant, size, Utc::now()).await;
        sparse(&root, &path.full, size);
        paths.push(path);
    }
    server.project_usage().await.expect("capacity measures");
    let before = usage(server, &admin, month).await;
    let capacity = before.storage.as_ref().expect("measured capacity");
    assert_eq!(capacity.standalone_bytes, 10 * GIB);
    assert_eq!(before.total_bytes, 30 * GIB);
    let estimate = before.estimate.clone().expect("last month is priced");
    let total = estimate.total_amount.as_ref().expect("a whole estimate");
    assert_eq!(total.as_str(), "20");

    let (status, policy) = get(server, &admin, "tenant/policy").await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    let limit = json!({
        "expected_revision": policy["revision"],
        "resources": { "object_storage": { "bytes": 9 * GIB, "on_exhaustion": "reject" } },
    });
    let (status, body) = send_uri(
        server,
        &admin,
        Method::PUT,
        "/v1/tenants/test-tenant-1/tenant/policy/resources",
        Some(&limit),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    plan_until(server, &editor, b"one more File", false).await;

    let objects = listed(server, &admin, 100).await;
    let chosen = objects
        .iter()
        .find(|object| object.size_bytes == 2 * GIB)
        .expect("the 2 GiB File is listed");
    let chosen = files(std::slice::from_ref(chosen))
        .pop_first()
        .expect("a File is chosen");
    assert_eq!(chosen, upload_of(&paths[0].full));
    let other = server
        .seed_tenant("over-quota-other")
        .await
        .expect("tenant seeds");
    let foreign_key = server
        .bootstrap_service_in_tenant(other, "over-quota-foreign", &["editor"])
        .await
        .expect("foreign editor bootstraps");
    let foreign_jwt = server
        .exchange_api_key(foreign_key.api_key().expect("an API key"))
        .await
        .expect("the key exchanges");
    let foreign = upload_file_in(server, "over-quota-other", &foreign_jwt, b"foreign").await;
    let mut conn = server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant connection opens");
    let bound: Uuid = sqlx::query_scalar(
        "SELECT id FROM wyrd.storage_multipart_uploads WHERE card_uid IS NOT NULL LIMIT 1",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("a Card owns an upload");
    conn.commit().await.expect("the read commits");
    for (jwt, upload, status, code) in [
        (
            &admin,
            UploadId::from_uuid(bound).to_string(),
            StatusCode::CONFLICT,
            "WYRD_STORAGE_409_UPLOAD_CARD_OWNED",
        ),
        (
            &admin,
            upload_of(&foreign),
            StatusCode::NOT_FOUND,
            "WYRD_STORAGE_404_UPLOAD_NOT_FOUND",
        ),
        (
            &admin,
            upload_of(&stale),
            StatusCode::NOT_FOUND,
            "WYRD_STORAGE_404_UPLOAD_NOT_FOUND",
        ),
        (
            &wildcard,
            chosen.clone(),
            StatusCode::FORBIDDEN,
            "WYRD_PERMISSION_403_DENIED_RBAC",
        ),
    ] {
        let (answered, body) = delete_standalone_file(server, jwt, &upload).await;
        assert_eq!((answered, body["code"].as_str()), (status, Some(code)));
    }
    assert!(root.join(&foreign).exists(), "a foreign File survives");
    server
        .flush_bifrost()
        .await
        .expect("the inventory publishes");
    assert_eq!(
        listed(server, &admin, 100).await,
        objects,
        "no refusal removes an object"
    );

    let (status, body) = delete_standalone_file(server, &admin, &chosen).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(!root.join(&paths[0].full).exists(), "the bytes are deleted");
    server
        .flush_bifrost()
        .await
        .expect("the inventory publishes");
    let after = page(server, &admin, 100, None).await;
    assert!(!files(&after.items).contains(&chosen));
    let pending = usage(server, &admin, month).await;
    let capacity = pending.storage.as_ref().expect("measured capacity");
    assert_eq!(capacity.standalone_bytes, 10 * GIB, "not measured yet");
    assert!(
        after.capacity_pending_until >= Some(capacity.measured_at),
        "the listing shows a deletion this capacity does not cover"
    );
    plan_until(server, &editor, b"one more File", false).await;

    // The next measurement follows the deletion by more than two clocks can
    // differ, as an hourly one does.
    let covered_from = after.capacity_pending_until.expect("a deletion");
    while Utc::now() <= covered_from + TimeDelta::seconds(1) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    server.meter_storage().await.expect("capacity measures");
    let measured = usage(server, &admin, month).await;
    let capacity = measured.storage.as_ref().expect("measured capacity");
    assert_eq!(capacity.standalone_bytes, 8 * GIB);
    let covered = page(server, &admin, 100, None).await;
    assert!(covered.capacity_pending_until < Some(capacity.measured_at));
    plan_until(server, &editor, b"one more File", true).await;
    for report in [&pending, &measured] {
        assert_eq!(report.total_bytes, before.total_bytes);
        assert_eq!(report.buckets, before.buckets);
        assert_eq!(report.estimate, before.estimate);
    }

    registered
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}
