//! Uploaded verification Files through the hosted evidence reader, against
//! the in-process server, its object inventory, and the repository Postgres.
//!
//! Each File is uploaded through the shared storage lifecycle, so the reader
//! locates it only through the completed upload record production writes.

use std::collections::{BTreeMap, BTreeSet};

use skald_spec::{MediaFormat, MediaSource};
use vala_verify::blocks::{
    ActionExecutor, BlockCall, BlockError, CallInput, CallValue, EvidenceReader, Position,
    ToolCallsOwner,
};
use wyrd_server_verification::hosted::HostedLimits;
use wyrd_server_verification::hosted::evidence::TenantEvidence;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::verifier::Action;
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{CallProvenance, Citation, InputDeclaration, Locator};
use wyrd_testing::{Bootstrap, WyrdTestServer};

use crate::pg_hosted_artifacts::user;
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
