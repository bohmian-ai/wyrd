//! Uploads publish exactly the supplied files.

use std::fs;

use tempfile::TempDir;
use wyrd_spec::card::artifact::ArtifactSpec;
use wyrd_spec::card::common::NonSecretValue;
use wyrd_spec::envelope::Metadata;

use super::ArtifactUpload;

/// Artifact metadata named `policies`.
///
/// # Panics
/// Never; the name is valid.
fn metadata() -> Metadata {
    serde_json::from_value(serde_json::json!({"name": "policies"})).expect("metadata")
}

/// A `file` Artifact spec.
fn spec() -> ArtifactSpec {
    ArtifactSpec {
        artifact_kind: "file".to_owned(),
        ..ArtifactSpec::default()
    }
}

/// The manifest paths of `upload`'s one submission, which an Artifact
/// upload always produces.
///
/// # Panics
/// Panics when `upload` holds no submission.
fn paths(upload: &ArtifactUpload) -> Vec<&str> {
    upload.input.submissions[0]
        .artifacts
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect()
}

/// A directory holding `files`.
///
/// # Panics
/// Panics when a file cannot be written.
fn tree(files: &[(&str, &[u8])]) -> TempDir {
    let root = TempDir::new().expect("root");
    for (path, bytes) in files {
        let path = root.path().join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        fs::write(path, bytes).expect("file");
    }
    root
}

/// A file keeps its basename without its parent being scanned, and a
/// directory keeps every regular file, a Card-document name included.
///
/// # Panics
/// Panics when a file is dropped, added, or renamed.
#[test]
fn uploads_publish_exactly_the_supplied_files() {
    let root = tree(&[
        ("card.json", b"{}"),
        ("docs/a.txt", b"a"),
        ("b.yaml", b"b: 1"),
    ]);
    let file = ArtifactUpload::prepare(&root.path().join("docs/a.txt"), metadata(), spec())
        .expect("file uploads");
    assert_eq!(paths(&file), ["a.txt"]);
    let dir = ArtifactUpload::prepare(root.path(), metadata(), spec()).expect("dir uploads");
    assert_eq!(paths(&dir), ["b.yaml", "card.json", "docs/a.txt"]);
    assert!(dir.input.submissions[0].spec.get("metadata").is_none());
}

/// Blank kinds, links, and empty directories fail before any declaration,
/// each as a validation error whose rule names the repair, while manual
/// metadata and unparsed documents upload as ordinary files.
///
/// # Panics
/// Panics when a refused upload prepares or is refused under another code
/// or rule.
#[test]
fn uploads_refuse_invalid_sources_and_reports() {
    let root = tree(&[("policy.md", b"# Refunds")]);
    let blank = ArtifactSpec {
        artifact_kind: " ".to_owned(),
        ..ArtifactSpec::default()
    };
    assert!(ArtifactUpload::prepare(root.path(), metadata(), blank).is_err());
    // A manually authored `extraction` metadata value is ordinary metadata.
    let mut manual = spec();
    manual.metadata.insert(
        "extraction".to_owned(),
        NonSecretValue::Str("mine".to_owned()),
    );
    assert!(ArtifactUpload::prepare(root.path(), metadata(), manual).is_ok());
    // Generated-looking paths and unparseable documents are ordinary files.
    let ordinary = tree(&[
        ("extracted/policy.md.json", b"{}"),
        ("broken.pdf", b"%PDF-1.4 truncated"),
    ]);
    let upload = ArtifactUpload::prepare(ordinary.path(), metadata(), spec()).expect("uploads");
    assert_eq!(paths(&upload), ["broken.pdf", "extracted/policy.md.json"]);

    let empty = TempDir::new().expect("empty");
    let linked = tree(&[("a.txt", b"a")]);
    std::os::unix::fs::symlink(linked.path().join("a.txt"), linked.path().join("b.txt"))
        .expect("link");
    for (source, rule) in [
        (empty.path().to_path_buf(), "artifact_source_empty"),
        (linked.path().to_path_buf(), "artifact_source_regular"),
        (linked.path().join("b.txt"), "artifact_source_regular"),
    ] {
        let refused = ArtifactUpload::prepare(&source, metadata(), spec())
            .expect_err("refused before declaring");
        let problem = refused.as_problem_json();
        assert_eq!(
            (refused.code(), &problem["details"]["rule"]),
            ("WYRD_SPEC_400_VALIDATION", &serde_json::json!(rule)),
            "{}: {problem}",
            source.display()
        );
        assert_eq!(problem["details"]["field"], "source", "{problem}");
    }
}
