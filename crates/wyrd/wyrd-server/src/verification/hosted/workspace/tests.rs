//! Workspaces stay inside their directory, inside their limits, serve the
//! actual lines of their files, and extract only on request.

use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;
use wyrd_spec::verification::execution::Locator;

use super::super::zipped;
use super::*;

/// The stable code and repair rule of a refused tool call.
///
/// # Panics
/// Panics when `result` succeeded.
fn refusal(result: Result<Value, ToolError>) -> (String, Value) {
    let error = result.expect_err("refused");
    let rule = error
        .safe_details()
        .map_or(Value::Null, |details| details["rule"].clone());
    (error.code(), rule)
}

/// The expected refusal for repair `rule`.
fn invalid(rule: &str) -> (String, Value) {
    ("WYRD_SPEC_400_VALIDATION".to_owned(), json!(rule))
}

/// One staged file at `path`, sourced from the `evidence` slot.
///
/// # Panics
/// Never; the slot name is valid.
fn staged(path: &str, bytes: Vec<u8>, format: MediaFormat) -> Staged {
    Staged {
        path: path.to_owned(),
        bytes,
        format: Some(format),
        sources: BTreeSet::from([SlotName::new("evidence").expect("slot")]),
    }
}

/// `locator` as its wire JSON.
///
/// # Panics
/// Panics when the locator does not serialize.
fn loc(locator: Locator) -> Value {
    serde_json::to_value(locator).expect("locator serializes")
}

/// A literal, case-insensitive `fs.search` for `query` over every file.
fn query(query: &str) -> Search {
    Search {
        query: query.to_owned(),
        ..Search::default()
    }
}

/// The fixture document bytes of `name`.
///
/// # Panics
/// Panics when the fixture is missing.
fn sample(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/../../../fixtures/cards/verifier_building_blocks/samples/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("fixture")
}

/// Materialize `files` under default limits.
///
/// # Errors
/// Returns [`Workspace::materialize`]'s refusal.
fn open(files: Vec<Staged>) -> Result<Workspace, BlockError> {
    Workspace::materialize(files, HostedLimits::default(), None)
}

/// A gzip tar holding `entries`, each a raw header name, type, and body.
///
/// # Panics
/// Panics when a name exceeds the header or the archive cannot be written.
fn targz(entries: &[(&[u8], tar::EntryType, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for (name, kind, body) in entries {
        let mut header = tar::Header::new_gnu();
        header.as_gnu_mut().expect("gnu header").name[..name.len()].copy_from_slice(name);
        header.set_entry_type(*kind);
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        if *kind == tar::EntryType::Symlink {
            header.set_link_name("/etc/passwd").expect("link name");
        }
        header.set_cksum();
        builder.append(&header, *body).expect("append entry");
    }
    builder
        .into_inner()
        .expect("finish tar")
        .finish()
        .expect("finish gzip")
}

/// `fs.read` serves a file's actual lines unparsed, refuses directories
/// and binary documents, and `fs.extract` writes the extraction to a new
/// `/work` file that `fs.read` then serves, never overwriting one.
///
/// # Panics
/// Panics when a file is parsed on read, a refusal is accepted, or an
/// extraction output is lost or overwritten.
#[test]
fn workspace_reads_lines_and_extracts_on_request() {
    let workspace = open(vec![
        staged("/inputs/deck.pdf", sample("sample.pdf"), MediaFormat::Pdf),
        staged(
            "/inputs/memo.docx",
            sample("sample.docx"),
            MediaFormat::Docx,
        ),
        staged(
            "/inputs/data.json",
            br#"{"total": 42}"#.to_vec(),
            MediaFormat::Json,
        ),
        staged(
            "/inputs/policy/refunds.md",
            b"# Refunds\nwithin 30 days\n".to_vec(),
            MediaFormat::Markdown,
        ),
    ])
    .expect("materializes");

    assert_eq!(
        workspace.read("/inputs/data.json", 0).expect("json")["units"],
        json!([{"locator": loc(Locator::Lines { start: 1, end: 1 }), "text": r#"{"total": 42}"#}])
    );
    assert_eq!(
        workspace
            .read("/inputs/policy/refunds.md", 1)
            .expect("markdown")["units"],
        json!([{"locator": loc(Locator::Lines { start: 2, end: 2 }), "text": "within 30 days"}])
    );
    for (refused, rule) in [
        ("/inputs/memo.docx", "utf8_text"),
        ("/inputs/policy", "regular_file"),
        ("/inputs", "regular_file"),
        ("/work", "regular_file"),
        ("/inputs/missing.md", "workspace_missing"),
    ] {
        assert_eq!(
            refusal(workspace.read(refused, 0)),
            invalid(rule),
            "{refused}"
        );
    }

    let extracted = workspace
        .extract("/inputs/deck.pdf", "/work/deck.json")
        .expect("pdf extracts");
    assert_eq!(
        extracted,
        json!({"output_path": "/work/deck.json", "sources": ["evidence"], "extractor_version": EXTRACT_VERSION, "evidence": true})
    );
    let output: Value = serde_json::from_slice(
        &std::fs::read(workspace.work_dir().join("deck.json")).expect("output"),
    )
    .expect("output is JSON");
    assert_eq!(output["pages"][0]["text"], "Refunds");
    assert!(
        workspace.read("/work/deck.json", 0).expect("output reads")["units"]
            .as_array()
            .is_some_and(|units| !units.is_empty())
    );
    assert!(
        workspace
            .extract("/inputs/memo.docx", "/work/nested/memo.json")
            .is_ok()
    );
    for (path, output, rule) in [
        ("/inputs/deck.pdf", "/work/deck.json", "output_exists"),
        ("/inputs/deck.pdf", "/inputs/deck.json", "output_path"),
        ("/inputs/deck.pdf", "/work/../deck.json", "output_path"),
        ("/inputs/policy", "/work/policy.json", "regular_file"),
        (
            "/inputs/missing.pdf",
            "/work/missing.json",
            "workspace_missing",
        ),
    ] {
        assert_eq!(
            refusal(workspace.extract(path, output)),
            invalid(rule),
            "{path} -> {output}"
        );
    }
    let mut corrupt = staged(
        "/inputs/bad.pdf",
        b"%PDF-1.4 truncated".to_vec(),
        MediaFormat::Pdf,
    );
    corrupt.format = None;
    let workspace = open(vec![corrupt]).expect("materializes");
    assert_eq!(
        refusal(workspace.extract("/inputs/bad.pdf", "/work/bad.json")),
        invalid("extraction_refused")
    );
    assert!(!workspace.work_dir().join("bad.json").exists());
    let mut entries: Vec<_> = std::fs::read_dir(&workspace.root)
        .expect("root")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        ["inputs", "staging", "work"],
        "a refused extraction leaves no temporary file"
    );
    assert_eq!(
        std::fs::read_dir(workspace.root.join("staging"))
            .expect("staging")
            .count(),
        0,
        "every staged input was placed"
    );
}

/// `fs.search` returns one hit per matching line in path then line order,
/// literal and case-insensitive by default, with regex, case, path, and
/// glob controls; hidden files are searched and binary ones skipped. A
/// regex spanning a long line still yields its hit with a bounded snippet.
///
/// # Panics
/// Panics when a hit is missing, extra, misordered, or a bad pattern is
/// accepted.
#[test]
fn workspace_search_matches_lines() {
    let workspace = open(vec![
        staged(
            "/inputs/policy/refunds.md",
            b"Refunds within 30 days\nno refund after 60 days\n".to_vec(),
            MediaFormat::Markdown,
        ),
        staged(
            "/inputs/policy/.hidden.txt",
            b"REFUND hidden".to_vec(),
            MediaFormat::Text,
        ),
        staged(
            "/inputs/other/refunds.md",
            b"refund elsewhere".to_vec(),
            MediaFormat::Markdown,
        ),
        staged(
            "/inputs/memo.docx",
            zipped(&[("refund.txt", "refund")]),
            MediaFormat::Docx,
        ),
    ])
    .expect("materializes");
    let hits = |search: Search| {
        workspace
            .search(&search, &EvidenceReferences::new())
            .expect("search")["matches"]
            .as_array()
            .expect("matches")
            .iter()
            .map(|hit| {
                format!(
                    "{}:{}",
                    hit["path"].as_str().expect("path"),
                    hit["locator"]["lines"]["start"]
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        hits(query("refund")),
        [
            "/inputs/other/refunds.md:1",
            "/inputs/policy/.hidden.txt:1",
            "/inputs/policy/refunds.md:1",
            "/inputs/policy/refunds.md:2",
        ]
    );
    let found = workspace
        .search(&query("after"), &EvidenceReferences::new())
        .expect("search");
    assert_eq!(
        found["matches"],
        json!([{
            "path": "/inputs/policy/refunds.md",
            "locator": loc(Locator::Lines { start: 2, end: 2 }),
            "snippet": "no refund after 60 days",
            "sources": ["evidence"],
        }])
    );
    let exact = Search {
        case_sensitive: true,
        ..query("Refund")
    };
    assert_eq!(hits(exact), ["/inputs/policy/refunds.md:1"]);
    let pattern = Search {
        regex: true,
        ..query(r"\d+ days$")
    };
    assert_eq!(
        hits(pattern),
        ["/inputs/policy/refunds.md:1", "/inputs/policy/refunds.md:2"]
    );
    assert_eq!(hits(query("d+ days")), Vec::<String>::new());
    let scoped = |path: &str, glob: Option<&str>| Search {
        path: Some(path.to_owned()),
        glob: glob.map(str::to_owned),
        ..query("refund")
    };
    assert_eq!(hits(scoped("/inputs/policy", None)).len(), 3);
    assert_eq!(hits(scoped("/inputs/policy/refunds.md", None)).len(), 2);
    assert_eq!(hits(scoped("/inputs", Some("*.md"))).len(), 3);
    assert_eq!(hits(scoped("/inputs", Some("policy/*.md"))).len(), 2);
    assert_eq!(hits(scoped("/inputs", Some("**/*.txt"))).len(), 1);
    assert_eq!(hits(scoped("/inputs", Some("*/refunds.md"))).len(), 3);
    assert!(hits(scoped("/inputs", Some("inputs/*.md"))).is_empty());
    let rooted = Search {
        glob: Some("inputs/other/*".to_owned()),
        ..query("refund")
    };
    assert_eq!(hits(rooted), ["/inputs/other/refunds.md:1"]);
    for (refused, rule) in [
        (
            Search {
                regex: true,
                ..query("(")
            },
            "search_pattern",
        ),
        (
            Search {
                glob: Some("/inputs/*".to_owned()),
                ..query("refund")
            },
            "search_glob",
        ),
        (
            Search {
                glob: Some("../*".to_owned()),
                ..query("refund")
            },
            "search_glob",
        ),
        (scoped("/inputs/missing", None), "workspace_missing"),
        (query(""), "search_query"),
    ] {
        assert_eq!(
            refusal(workspace.search(&refused, &EvidenceReferences::new())),
            invalid(rule),
            "{refused:?}"
        );
    }
    let record = format!("lead\nREFUND {}\n", "é".repeat(35_000));
    let wide = open(vec![staged(
        "/inputs/record.txt",
        record.into_bytes(),
        MediaFormat::Text,
    )])
    .expect("materializes");
    let found = wide
        .search(
            &Search {
                regex: true,
                ..query("REFUND.*")
            },
            &EvidenceReferences::new(),
        )
        .expect("search");
    let [hit] = found["matches"].as_array().expect("matches").as_slice() else {
        panic!("one bounded hit: {found}");
    };
    assert_eq!(hit["locator"], loc(Locator::Lines { start: 2, end: 2 }));
    assert_eq!(hit["sources"], json!(["evidence"]));
    assert!(
        hit["snippet"]
            .as_str()
            .expect("snippet")
            .starts_with("REFUND é")
    );
    assert!(found.to_string().len() <= HostedLimits::default().tool_result_max_bytes);
}

/// Tool output names the original slot behind an `/inputs` file even when
/// the workspace path shares nothing with the slot name; `/work` files,
/// being derived, name none.
///
/// # Panics
/// Panics when a slot is missing, inferred, or attached to a work file.
#[test]
fn workspace_tools_name_original_slots() {
    let workspace = open(vec![Staged {
        path: "/inputs/manual.txt".to_owned(),
        bytes: b"refunds within 30 days".to_vec(),
        format: Some(MediaFormat::Text),
        sources: BTreeSet::from([SlotName::new("policy").expect("slot")]),
    }])
    .expect("materializes");
    std::fs::write(workspace.work_dir().join("copy.txt"), "refunds noted").expect("work");
    assert_eq!(
        workspace.read("/inputs/manual.txt", 0).expect("read")["sources"],
        json!(["policy"])
    );
    assert_eq!(
        workspace.list("/inputs").expect("list")["files"][0]["sources"],
        json!(["policy"])
    );
    let found = workspace
        .search(&query("refunds"), &EvidenceReferences::new())
        .expect("search");
    assert_eq!(found["matches"][0]["sources"], json!(["policy"]));
    assert_eq!(found["matches"][1]["sources"], json!([]));
    assert_eq!(
        workspace.read("/work/copy.txt", 0).expect("read")["sources"],
        json!([])
    );
}

/// A unit longer than the result limit is read whole by following `next`:
/// its pieces keep the original locator, valid UTF-8, and every character,
/// and each response's actual JSON size fits even when escaping inflates
/// quote- and control-heavy text.
///
/// # Panics
/// Panics when text is lost, a locator changes, or a response overflows.
#[test]
fn workspace_reads_long_units_in_pieces() {
    let max = 512;
    let line = "\"\u{1}é\\".repeat(400);
    let workspace = Workspace::materialize(
        vec![staged(
            "/inputs/long.txt",
            format!("{line}\nshort").into_bytes(),
            MediaFormat::Text,
        )],
        HostedLimits {
            tool_result_max_bytes: max,
            ..HostedLimits::default()
        },
        None,
    )
    .expect("materializes");
    let mut text = String::new();
    let mut start = 0;
    let mut reads = 0;
    loop {
        let read = workspace.read("/inputs/long.txt", start).expect("read");
        assert!(read.to_string().len() <= max, "{}", read.to_string().len());
        for unit in read["units"].as_array().expect("units") {
            if unit["locator"] == loc(Locator::Lines { start: 1, end: 1 }) {
                text.push_str(unit["text"].as_str().expect("text"));
            } else {
                assert_eq!(unit["text"], "short");
            }
        }
        reads += 1;
        match read["next"].as_u64() {
            Some(next) => start = usize::try_from(next).expect("index"),
            None => break,
        }
    }
    assert_eq!(text, line);
    assert!(reads > 1);

    let cramped = Workspace::materialize(
        vec![staged(
            &format!("/inputs/{}.txt", "a".repeat(64)),
            b"x".to_vec(),
            MediaFormat::Text,
        )],
        HostedLimits {
            tool_result_max_bytes: 96,
            ..HostedLimits::default()
        },
        None,
    )
    .expect("materializes");
    assert!(
        cramped
            .read(&format!("/inputs/{}.txt", "a".repeat(64)), 0)
            .is_err()
    );
}

/// Listing and searching a `/work` tree of many empty files stop at the
/// result limit and say so, instead of collecting the whole tree.
///
/// # Panics
/// Panics when a result overflows or hides its truncation.
#[test]
fn workspace_results_stop_at_the_limit() {
    let max = 1024;
    let workspace = Workspace::materialize(
        Vec::new(),
        HostedLimits {
            tool_result_max_bytes: max,
            ..HostedLimits::default()
        },
        None,
    )
    .expect("materializes");
    for index in 0..2_000 {
        let body = if index % 2 == 0 { "needle" } else { "" };
        std::fs::write(workspace.work_dir().join(format!("f{index}.txt")), body)
            .expect("work file");
    }
    for result in [
        workspace.list("/work").expect("list"),
        workspace
            .search(&query("needle"), &EvidenceReferences::new())
            .expect("search"),
    ] {
        assert!(result.to_string().len() <= max);
        assert_eq!(result["truncated"], true);
    }
}

/// Archives unpack under their own path, typed by extension; links,
/// escaping entries, and bombs are refused.
///
/// # Panics
/// Panics when an unsafe archive materializes.
#[test]
fn workspace_unpacks_archives_safely() {
    let zip = zipped(&[
        ("docs/readme.md", "# Title\nbody"),
        ("raw.bin", "\u{0}\u{1}"),
    ]);
    let workspace = open(vec![staged("/inputs/bundle.zip", zip, MediaFormat::Zip)]).expect("zip");
    assert_eq!(
        workspace
            .read("/inputs/bundle.zip/docs/readme.md", 0)
            .expect("md")["units"][0]["text"],
        "# Title"
    );
    let mut fixed = staged(
        "/inputs/kept.zip",
        zipped(&[("a.txt", "a")]),
        MediaFormat::Zip,
    );
    fixed.format = None;
    let workspace = open(vec![fixed]).expect("fixed archive");
    assert!(workspace.inputs_dir().join("kept.zip").is_file());
    let tar = targz(&[(b"a/notes.txt", tar::EntryType::Regular, b"hello")]);
    let workspace = open(vec![staged("/inputs/b.tar.gz", tar, MediaFormat::TarGz)]).expect("tar");
    assert!(
        workspace
            .inputs_dir()
            .join("b.tar.gz/a/notes.txt")
            .is_file()
    );

    let refused = [
        staged(
            "/inputs/x.zip",
            zipped(&[("../evil.txt", "x")]),
            MediaFormat::Zip,
        ),
        staged(
            "/inputs/x.tar.gz",
            targz(&[(b"../evil.txt", tar::EntryType::Regular, b"x")]),
            MediaFormat::TarGz,
        ),
        staged(
            "/inputs/x.tar.gz",
            targz(&[(b"link", tar::EntryType::Symlink, b"")]),
            MediaFormat::TarGz,
        ),
        staged(
            "/inputs/x.tar.gz",
            targz(&[(
                b"zeros.txt",
                tar::EntryType::Regular,
                &vec![b'0'; 4 * 1024 * 1024],
            )]),
            MediaFormat::TarGz,
        ),
    ];
    for file in refused {
        let error = open(vec![file]).err().expect("refused");
        assert!(matches!(error, BlockError::Terminal { .. }), "{error}");
    }
}

/// Paths outside `/inputs` or `/work`, traversal, binary reads, links
/// under `/work`, and the scratch budget are refused.
///
/// # Panics
/// Panics when a refused path or budget is accepted.
#[test]
fn workspace_refuses_bad_paths_and_limits() {
    for path in [
        "/inputs/../x.txt",
        "/etc/x.txt",
        "/inputs//x.txt",
        "/inputs/./x.txt",
    ] {
        assert!(
            open(vec![staged(path, b"x".to_vec(), MediaFormat::Text)]).is_err(),
            "{path}"
        );
    }
    let limits = HostedLimits {
        scratch_max_bytes: 4,
        ..HostedLimits::default()
    };
    assert!(
        Workspace::materialize(
            vec![staged(
                "/inputs/a.txt",
                b"hello".to_vec(),
                MediaFormat::Text
            )],
            limits,
            None
        )
        .is_err()
    );

    let workspace = open(vec![staged(
        "/inputs/img.png",
        b"\x89PNG\r\n\x1a\n".to_vec(),
        MediaFormat::Png,
    )])
    .expect("binary materializes");
    assert_eq!(
        refusal(workspace.read("/inputs/img.png", 0)),
        invalid("utf8_text")
    );
    std::os::unix::fs::symlink("/etc/hostname", workspace.work_dir().join("link.txt"))
        .expect("link");
    assert_eq!(
        refusal(workspace.read("/work/link.txt", 0)),
        invalid("regular_file")
    );
    assert_eq!(
        refusal(workspace.read("/work/../inputs/img.png", 0)),
        invalid("workspace_path")
    );
    assert_eq!(refusal(workspace.list("/etc")), invalid("workspace_path"));
    assert_eq!(
        refusal(workspace.extract("/inputs/img.png", "/work/img.json")),
        invalid("extractable_document")
    );
}

/// `fs.write` creates and replaces regular `/work` files with their parents
/// and reads back exactly; it refuses `/inputs`, traversal, a file or link
/// as a parent or target, and content over the `/work` budget, which counts
/// a replaced file once, leaving every refused location untouched.
///
/// # Panics
/// Panics when a write differs or a refused write changes the workspace.
#[test]
fn workspace_writes_private_scratch() {
    let limits = HostedLimits {
        work_write_max_bytes: 16,
        ..HostedLimits::default()
    };
    let workspace = Workspace::materialize(
        vec![staged(
            "/inputs/a.txt",
            b"input".to_vec(),
            MediaFormat::Text,
        )],
        limits,
        None,
    )
    .expect("workspace");
    assert_eq!(
        workspace
            .write("/work/notes/day 1/é.md", "draft")
            .expect("written"),
        json!({"path": "/work/notes/day 1/é.md", "bytes": 5})
    );
    assert_eq!(
        workspace
            .write("/work/notes/day 1/é.md", "final text!!")
            .expect("replaced"),
        json!({"path": "/work/notes/day 1/é.md", "bytes": 12})
    );
    assert_eq!(
        std::fs::read_to_string(workspace.work_dir().join("notes/day 1/é.md")).expect("read"),
        "final text!!"
    );
    assert_eq!(
        refusal(workspace.write("/work/other.md", "12345")),
        invalid("work_budget"),
        "twelve held plus five passes sixteen"
    );
    workspace
        .write("/work/notes/day 1/é.md", "sixteen bytes!!!")
        .expect("a replacement counts the replaced file once");
    for path in [
        "/inputs/a.txt",
        "/inputs/new.txt",
        "/work/../inputs/a.txt",
        "/work//x.md",
        "/work/./x.md",
        "/etc/x.md",
        "/work",
    ] {
        assert_eq!(
            refusal(workspace.write(path, "x")),
            invalid("write_path"),
            "{path}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(workspace.inputs_dir().join("a.txt")).expect("input"),
        "input"
    );
    std::fs::write(workspace.work_dir().join("flat"), b"").expect("file");
    assert_eq!(
        refusal(workspace.write("/work/flat/child.md", "x")),
        invalid("write_parent")
    );
    let outside = tempfile::tempdir().expect("outside");
    std::os::unix::fs::symlink(outside.path(), workspace.work_dir().join("escape")).expect("link");
    assert_eq!(
        refusal(workspace.write("/work/escape/deeper/x.md", "x")),
        invalid("write_parent")
    );
    std::os::unix::fs::symlink(
        outside.path().join("target.md"),
        workspace.work_dir().join("linked.md"),
    )
    .expect("link");
    assert_eq!(
        refusal(workspace.write("/work/linked.md", "x")),
        invalid("regular_file")
    );
    assert_eq!(
        refusal(workspace.write("/work/notes", "x")),
        invalid("regular_file")
    );
    assert_eq!(
        std::fs::read_dir(outside.path()).expect("outside").count(),
        0,
        "no write followed a link out of /work"
    );
    let big = HostedLimits {
        work_write_max_bytes: 4,
        ..HostedLimits::default()
    };
    let small = Workspace::materialize(Vec::new(), big, None).expect("workspace");
    assert_eq!(
        refusal(small.write("/work/new/deep/x.md", "hello")),
        invalid("work_budget")
    );
    assert!(
        !small.work_dir().join("new").exists(),
        "a refused write creates no parent"
    );
}

/// A snapshot whose caller is cancelled keeps the `/work` writer turn until
/// its blocking read ends, so no writer changes the tree mid-read.
///
/// # Panics
/// Panics when the runtime cannot build, the file cannot be written, or the
/// turn is released before the read ends.
#[test]
fn cancelled_snapshot_keeps_writer_exclusion() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let workspace = Arc::new(
            Workspace::materialize(Vec::new(), HostedLimits::default(), None).expect("workspace"),
        );
        std::fs::write(workspace.work_dir().join("notes.md"), b"x").expect("write");
        let (release, held) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || held.recv());
        let work = tokio_util::task::TaskTracker::new();
        let mut freeze = Box::pin(workspace.freeze("/work/notes.md", &work));
        let polled =
            std::future::poll_fn(|cx| std::task::Poll::Ready(freeze.as_mut().poll(cx))).await;
        assert!(polled.is_pending(), "the read waits for the blocking pool");
        drop(freeze);
        assert!(
            workspace.writer.try_lock().is_err(),
            "the queued read still owns the turn"
        );
        release.send(()).expect("release");
        blocker.await.expect("blocker").expect("released");
        let _turn = workspace.writer().await;
    });
}

/// Whether `result` is a host stop carrying a busy refusal naming `what`,
/// which the Agent session turns into a busy block rather than a tool
/// result the model sees.
fn busy_stop(result: &Result<Value, ToolError>, what: &str) -> bool {
    matches!(
        result,
        Err(ToolError::Invocation { cause: Some(cause), .. })
            if matches!(
                cause.downcast_ref::<BlockError>(),
                Some(BlockError::Busy { reason }) if reason.contains(what)
            )
    )
}

/// `fs.extract` charges process memory for the document it reads and the
/// output it builds while it runs, and process scratch for its output; a
/// charge either ledger cannot grant, including memory for the encoded
/// output of a document that fits, stops the call busy before it writes,
/// and every charge but the written output's scratch and its evidence
/// view's memory returns when it ends; the view's returns with the
/// workspace.
///
/// # Panics
/// Panics when a refused extraction is not a busy stop, writes its output,
/// or leaves a charge, or the extraction that fits holds memory beyond its
/// evidence view's text or past the workspace.
#[test]
fn extraction_charges_process_memory_and_scratch() {
    let text = "alpha\nbeta\n".repeat(64).into_bytes();
    let size = text.len() as u64;
    let open = |memory: u64, scratch: u64| {
        let scratch = ByteLedger::new(scratch);
        let mut workspace = Workspace::materialize(
            vec![staged("/inputs/a.txt", text.clone(), MediaFormat::Text)],
            HostedLimits::default(),
            ScratchRoot {
                dir: std::env::temp_dir(),
                ledger: scratch.clone(),
            },
        )
        .expect("materializes");
        let memory = ByteLedger::new(memory);
        workspace.memory = Some(memory.clone());
        (workspace, memory, scratch)
    };

    let (workspace, memory, _) = open(size - 1, 1 << 20);
    let refused = workspace.extract("/inputs/a.txt", "/work/a.json");
    assert!(busy_stop(&refused, "memory"), "{refused:?}");
    assert_eq!(memory.used(), 0);

    let (workspace, memory, _) = open(size + 1, 1 << 20);
    let refused = workspace.extract("/inputs/a.txt", "/work/a.json");
    assert!(
        busy_stop(&refused, "memory"),
        "memory that holds the document but not its encoded output: {refused:?}"
    );
    assert_eq!(memory.used(), 0);
    assert!(!workspace.work_dir().join("a.json").exists());

    let (workspace, memory, scratch) = open(1 << 20, size + 1);
    let refused = workspace.extract("/inputs/a.txt", "/work/a.json");
    assert!(busy_stop(&refused, "scratch"), "{refused:?}");
    assert_eq!(memory.used(), 0);
    assert_eq!(scratch.used(), size, "only the inputs stay charged");
    assert!(!workspace.work_dir().join("a.json").exists());

    let (workspace, memory, scratch) = open(1 << 20, 1 << 20);
    workspace
        .extract("/inputs/a.txt", "/work/a.json")
        .expect("extracts");
    let view_text = size - 128;
    let per_line = (size_of::<Unit>() + "evidence".len()) as u64;
    assert_eq!(
        memory.used(),
        size_of::<EvidenceUnits>() as u64 + 128 * per_line + view_text,
        "only the view owner and its 128 lines, without their newlines, stay held"
    );
    let written = std::fs::metadata(workspace.work_dir().join("a.json"))
        .expect("output")
        .len();
    assert_eq!(scratch.used(), size + written);
    drop(workspace);
    assert_eq!(
        memory.used(),
        0,
        "the view's memory returns with the workspace"
    );
}

/// An extracted view holds process memory for every unit it keeps, its
/// citation included, so null leaves with no text still hold their room.
/// Other work cannot take that room while the view is registered, and the
/// workspace's release returns it. An extraction whose work fits but whose
/// view does not stops busy and leaves no output or view behind.
///
/// # Panics
/// Panics when a retained view holds less than its units, its room is
/// promised twice, or a refused extraction leaves anything behind.
#[test]
fn extracted_views_stay_charged_for_their_units() {
    let nulls = json!([null, "", null, "", null, "", null, "", null, ""]);
    let bytes = serde_json::to_vec(&nulls).expect("serializes");
    let size = bytes.len() as u64;
    let open = |memory: u64| {
        let mut workspace = open(vec![staged(
            "/inputs/nulls.json",
            bytes.clone(),
            MediaFormat::Json,
        )])
        .expect("materializes");
        let memory = ByteLedger::new(memory);
        workspace.memory = Some(memory.clone());
        (workspace, memory)
    };

    let (workspace, memory) = open(1 << 20);
    workspace
        .extract("/inputs/nulls.json", "/work/nulls.json")
        .expect("extracts");
    let retained = memory.used();
    assert!(
        retained >= 10 * size_of::<Unit>() as u64,
        "{retained} held for ten units"
    );
    let locators: Vec<_> = workspace
        .units_of("/work/nulls.json")
        .expect("reads")
        .expect("an evidence view")
        .iter()
        .map(|(citation, _)| citation.locator.clone())
        .collect();
    assert_eq!(memory.used(), retained, "a view's reader holds no more");
    let pointers: Vec<_> = (0..10)
        .map(|leaf| Some(Locator::JsonPointer(format!("/{leaf}"))))
        .collect();
    assert_eq!(locators, pointers);
    assert!(
        memory.try_charge(memory.limit() - retained + 1).is_err(),
        "the view's room is not promised again"
    );
    let written = std::fs::metadata(workspace.work_dir().join("nulls.json"))
        .expect("output")
        .len();
    drop(workspace);
    assert_eq!(
        memory.used(),
        0,
        "the view's room returns with the workspace"
    );

    let (workspace, memory) = open(size + written + retained - 1);
    let refused = workspace.extract("/inputs/nulls.json", "/work/nulls.json");
    assert!(busy_stop(&refused, "memory"), "{refused:?}");
    assert_eq!(memory.used(), 0);
    assert!(!workspace.work_dir().join("nulls.json").exists());
    assert!(
        workspace.views.lock().expect("views").is_empty(),
        "no view is registered"
    );
}

/// Readers of an extracted view keep its one charge after the view is
/// gone: rewritten through `fs.write`, changed on disk and caught by the
/// digest check, or released with its workspace. New readers see no view;
/// retained readers keep the original units, clones add no charge, and the
/// last reader's drop returns the room once.
///
/// # Panics
/// Panics when invalidation or release frees room a reader still holds,
/// a stale view stays readable, or a reader loses its units.
#[test]
fn extracted_readers_keep_their_charge_until_the_last_drops() {
    type Reader = HeldUnits;
    let nulls = serde_json::to_vec(&json!([null, "", null, ""])).expect("serializes");
    let pointers: Vec<_> = (0..4)
        .map(|leaf| Some(Locator::JsonPointer(format!("/{leaf}"))))
        .collect();
    let extracted = || {
        let mut workspace = open(vec![staged(
            "/inputs/nulls.json",
            nulls.clone(),
            MediaFormat::Json,
        )])
        .expect("materializes");
        let memory = ByteLedger::new(1 << 20);
        workspace.memory = Some(memory.clone());
        workspace
            .extract("/inputs/nulls.json", "/work/view.json")
            .expect("extracts");
        let retained = memory.used();
        assert!(retained > 0);
        let readers = [(); 2].map(|()| {
            workspace
                .units_of("/work/view.json")
                .expect("reads")
                .expect("an evidence view")
        });
        assert_eq!(memory.used(), retained, "readers share the view's charge");
        (workspace, memory, retained, readers)
    };
    let held_until_last_drop =
        |memory: &ByteLedger, retained: u64, readers: [Reader; 2], how: &str| {
            assert_eq!(memory.used(), retained, "{how}: readers keep the charge");
            assert!(
                memory.try_charge(memory.limit() - retained + 1).is_err(),
                "{how}: the readers' room is not promised again"
            );
            let [first, last] = readers;
            drop(first);
            assert_eq!(memory.used(), retained, "{how}: the last reader keeps it");
            let locators: Vec<_> = last
                .iter()
                .map(|(citation, _)| citation.locator.clone())
                .collect();
            assert_eq!(locators, pointers, "{how}: the original units stay");
            drop(last);
            assert_eq!(
                memory.used(),
                0,
                "{how}: released once with the last reader"
            );
        };

    let (workspace, memory, retained, readers) = extracted();
    workspace
        .write("/work/view.json", "{}")
        .expect("rewrites the output");
    let stale = workspace.units_of("/work/view.json").expect("reads");
    assert!(stale.is_err(), "a rewritten output has no view");
    held_until_last_drop(&memory, retained, readers, "fs.write");

    let (workspace, memory, retained, readers) = extracted();
    std::fs::write(workspace.work_dir().join("view.json"), b"{}").expect("changes the output");
    let stale = workspace.units_of("/work/view.json").expect("reads");
    assert!(stale.is_err(), "a changed output has no view");
    assert!(workspace.views.lock().expect("views").is_empty());
    held_until_last_drop(&memory, retained, readers, "digest mismatch");

    let (workspace, memory, retained, readers) = extracted();
    drop(workspace);
    held_until_last_drop(&memory, retained, readers, "workspace release");
}

/// A mounted input's units stay charged with a reader that outlives its
/// workspace, and their room returns when that reader drops.
///
/// # Panics
/// Panics when the workspace's release frees a live reader's room.
#[test]
fn input_readers_outlive_their_workspace_charged() {
    let mut workspace = open(vec![staged(
        "/inputs/policy.txt",
        b"rule 1\nrule 2\n".to_vec(),
        MediaFormat::Text,
    )])
    .expect("materializes");
    let memory = ByteLedger::new(1 << 20);
    workspace.memory = Some(memory.clone());
    let reader = workspace
        .units_of("/inputs/policy.txt")
        .expect("materializes")
        .expect("an evidence view");
    let held = memory.used();
    assert!(held > 0);
    drop(workspace);
    assert_eq!(memory.used(), held, "the reader keeps its charge");
    assert_eq!(reader.len(), 2);
    drop(reader);
    assert_eq!(memory.used(), 0);
}

/// A file `artifacts.open` reads is charged to process memory for its
/// length before the read and stays charged while the caller holds its
/// bytes; a ledger that cannot hold it stops the open busy, reading nothing.
///
/// # Panics
/// Panics when the bytes are uncharged, the charge outlives them, or a
/// cramped ledger reads.
#[test]
fn opened_files_stay_charged_with_their_bytes() {
    let mut workspace = open(vec![staged(
        "/inputs/policy.txt",
        b"rule 1\nrule 2\n".to_vec(),
        MediaFormat::Text,
    )])
    .expect("materializes");
    let memory = ByteLedger::new(14);
    workspace.memory = Some(memory.clone());
    let opened = workspace.opened("/inputs/policy.txt").expect("opens");
    assert_eq!(
        (opened.bytes.as_slice(), opened.format),
        (&b"rule 1\nrule 2\n"[..], Some(MediaFormat::Text))
    );
    assert_eq!(memory.used(), 14, "the bytes are charged while held");
    assert!(
        matches!(
            workspace.opened("/inputs/policy.txt"),
            Err(ToolError::Invocation { cause: Some(cause), .. })
                if matches!(cause.downcast_ref(), Some(BlockError::Busy { .. }))
        ),
        "a second open the ledger cannot hold is a busy host stop"
    );
    drop(opened);
    assert_eq!(memory.used(), 0);
}

/// A charged workspace's scratch charge is its inputs plus what `/work`
/// holds plus the one write being admitted, never its unused room. A write
/// the shared process scratch ledger cannot hold beside another workspace
/// is refused as scratch, a write past the `/work` limit as the limit, and
/// the next admission returns bytes a removed file freed.
///
/// # Panics
/// Panics when a charge counts unused room or ignores the ledger.
#[test]
fn admitted_writes_charge_process_scratch() {
    let ledger = ByteLedger::new(1_000);
    let limits = HostedLimits {
        work_write_max_bytes: 500,
        ..HostedLimits::default()
    };
    let open = || {
        Workspace::materialize(
            vec![staged("/inputs/a.txt", vec![b'x'; 100], MediaFormat::Text)],
            limits,
            ScratchRoot {
                dir: std::env::temp_dir(),
                ledger: ledger.clone(),
            },
        )
        .expect("materializes")
    };

    let first = open();
    assert_eq!(ledger.used(), 100, "inputs are charged as written");
    assert_eq!(first.work_room(), 500);
    assert_eq!(ledger.used(), 100, "unused room is not charged");
    assert_eq!(first.admit_write(600), Err(WriteRefusal::Limit));
    assert_eq!(ledger.used(), 100);
    first.admit_write(200).expect("admits");
    assert_eq!(ledger.used(), 300, "the admitted write is charged");
    std::fs::write(first.work_dir().join("w.txt"), [b'y'; 200]).expect("work file");

    let second = open();
    second.admit_write(500).expect("admits");
    assert_eq!(ledger.used(), 900);
    std::fs::write(second.work_dir().join("w.txt"), [b'y'; 500]).expect("work file");
    first.admit_write(100).expect("admits");
    assert_eq!(ledger.used(), 1_000);
    assert_eq!(
        second.admit_write(1),
        Err(WriteRefusal::Limit),
        "/work is full"
    );
    std::fs::remove_file(second.work_dir().join("w.txt")).expect("removes");
    second.admit_write(0).expect("admits");
    assert_eq!(ledger.used(), 500, "a removed file returns its charge");

    let third = open();
    assert_eq!(
        third.admit_write(450),
        Err(WriteRefusal::Scratch),
        "process scratch is shared"
    );
    assert_eq!(ledger.used(), 600, "a refused write leaves no charge");

    drop(first);
    assert_eq!(ledger.used(), 200, "a dropped workspace returns its charge");
}

/// `fs.write` charges process scratch for what it adds to `/work`: a write
/// the shared ledger cannot hold stops the call busy and writes nothing,
/// and a replacement is charged only for the bytes it grows by once it
/// lands. While it lands, its temporary copy sits beside the file it
/// replaces, so that copy is charged too: a replacement whose final size
/// fits but whose copy does not stops busy and keeps the original.
///
/// # Panics
/// Panics when a write passes a full ledger, a replacement's copy goes
/// uncharged or its final bytes are charged twice, or a refused write
/// changes `/work`.
#[test]
fn writes_charge_process_scratch() {
    let ledger = ByteLedger::new(450);
    let workspace = Workspace::materialize(
        vec![staged("/inputs/a.txt", vec![b'x'; 100], MediaFormat::Text)],
        HostedLimits::default(),
        ScratchRoot {
            dir: std::env::temp_dir(),
            ledger: ledger.clone(),
        },
    )
    .expect("materializes");
    let written = workspace.work_dir().join("w.txt");

    workspace
        .write("/work/w.txt", &"y".repeat(150))
        .expect("writes");
    assert_eq!(ledger.used(), 250, "the written bytes are charged");
    workspace
        .write("/work/w.txt", &"y".repeat(200))
        .expect("a replacement whose copy fits writes");
    assert_eq!(ledger.used(), 300, "a replaced file is charged once");

    let refused = workspace.write("/work/w.txt", &"z".repeat(200));
    assert!(busy_stop(&refused, "scratch"), "{refused:?}");
    assert_eq!(
        std::fs::read_to_string(&written).expect("original"),
        "y".repeat(200),
        "a replacement whose copy does not fit keeps the original"
    );
    assert_eq!(ledger.used(), 300, "a refused replacement adds no charge");

    let refused = workspace.write("/work/more.txt", &"z".repeat(151));
    assert!(busy_stop(&refused, "scratch"), "{refused:?}");
    assert!(!workspace.work_dir().join("more.txt").exists());
    assert_eq!(ledger.used(), 300, "a refused write adds no charge");
}

/// A workspace whose directory cannot be removed keeps its whole scratch
/// charge, so a sibling is never promised bytes still on disk; one that is
/// removed returns its charge once.
///
/// # Panics
/// Panics when a surviving directory returns its charge, or a removed one
/// keeps it.
#[test]
fn surviving_workspace_keeps_its_scratch_charge() {
    let ledger = ByteLedger::new(1_000);
    let open = || {
        Workspace::materialize(
            vec![staged("/inputs/a.txt", vec![b'x'; 100], MediaFormat::Text)],
            HostedLimits::default(),
            ScratchRoot {
                dir: std::env::temp_dir(),
                ledger: ledger.clone(),
            },
        )
        .expect("materializes")
    };

    let removed = open();
    assert_eq!(ledger.used(), 100);
    drop(removed);
    assert_eq!(ledger.used(), 0, "a removed workspace returns its charge");

    let surviving = open();
    let locked = surviving.work_dir().join("locked");
    std::fs::create_dir(&locked).expect("a code-made directory");
    std::fs::write(locked.join("kept.txt"), b"k").expect("a code-made file");
    let unlocked = std::fs::metadata(&locked).expect("locked").permissions();
    let mut readonly = unlocked.clone();
    readonly.set_readonly(true);
    std::fs::set_permissions(&locked, readonly).expect("locks the directory");
    let root = surviving.root.clone();
    drop(surviving);
    assert!(
        locked.join("kept.txt").exists(),
        "the file survived removal"
    );
    assert_eq!(ledger.used(), 100, "surviving bytes stay charged");
    assert!(
        ledger.try_charge(901).is_err(),
        "a sibling cannot be promised the surviving bytes"
    );

    std::fs::set_permissions(&locked, unlocked).expect("unlocks the directory");
    std::fs::remove_dir_all(root).expect("removes the test directory");
}

/// A cleanup dropped before it runs, as when a runtime shuts down, keeps
/// its workspace's charge, since nothing confirmed the bytes are gone; a
/// released one returns it.
///
/// # Panics
/// Panics when an unrun cleanup returns its charge or a released one keeps
/// it.
#[test]
fn abandoned_cleanup_keeps_its_scratch_charge() {
    let ledger = ByteLedger::new(1_000);
    let released = Custody {
        charge: Some(Arc::new(std::sync::Mutex::new(
            ledger.try_charge(10).expect("fits"),
        ))),
        root: PathBuf::from("released"),
    };
    released.release();
    assert_eq!(ledger.used(), 0, "a confirmed cleanup returns its charge");
    let abandoned = Custody {
        charge: Some(Arc::new(std::sync::Mutex::new(
            ledger.try_charge(10).expect("fits"),
        ))),
        root: PathBuf::from("abandoned"),
    };
    drop(abandoned);
    assert_eq!(ledger.used(), 10, "an unconfirmed cleanup keeps its charge");
}

/// An archive unpacks from its staged file, so while it unpacks scratch
/// holds the compressed archive and its entries together: a ledger that
/// fits less than both refuses it busy and keeps nothing, and once it is
/// unpacked the staged archive is removed and only its entries stay
/// charged.
///
/// # Panics
/// Panics when the refusal is not busy or leaves a charge, or the unpacked
/// workspace keeps the staged archive or its charge.
#[test]
fn archives_unpack_beside_their_staged_file() {
    let (alpha, beta) = ("alpha\n".repeat(200), "beta\n".repeat(200));
    let archive = zipped(&[("a.txt", &alpha), ("b.txt", &beta)]);
    let expanded = (alpha.len() + beta.len()) as u64;
    let compressed = archive.len() as u64;
    let open = |room: u64| {
        let ledger = ByteLedger::new(room);
        let opened = Workspace::materialize(
            vec![staged(
                "/inputs/docs.zip",
                archive.clone(),
                MediaFormat::Zip,
            )],
            HostedLimits::default(),
            ScratchRoot {
                dir: std::env::temp_dir(),
                ledger: ledger.clone(),
            },
        );
        (opened, ledger)
    };

    let (refused, ledger) = open(compressed + expanded - 1);
    assert!(matches!(refused, Err(BlockError::Busy { .. })));
    assert_eq!(ledger.used(), 0, "a refused unpack keeps no charge");

    let (unpacked, ledger) = open(compressed + expanded);
    let workspace = unpacked.expect("unpacks");
    assert_eq!(
        ledger.used(),
        expanded,
        "the staged archive's charge returns"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.inputs_dir().join("docs.zip/a.txt")).expect("entry"),
        alpha
    );
    assert_eq!(
        std::fs::read_dir(workspace.root.join("staging"))
            .expect("staging")
            .count(),
        0,
        "the staged archive is removed"
    );
}

/// An `fs.search` in evidence view over `path` for `query`.
fn evidence_search(query: &str, path: &str) -> Search {
    Search {
        query: query.to_owned(),
        path: Some(path.to_owned()),
        view: View::Evidence,
        ..Search::default()
    }
}

/// The issued reference after `reference`, `ref-<scope>-<n + 1>`.
///
/// # Panics
/// Panics when `reference` is not an issued reference.
fn following(reference: &str) -> String {
    let (scope, number) = reference.rsplit_once('-').expect("an issued reference");
    let number: u64 = number.parse().expect("a reference number");
    format!("{scope}-{}", number + 1)
}

/// The evidence view cites JSON leaves by pointer and text lines by line,
/// each passage with a reference that resolves to that canonical citation;
/// a read longer than the result limit continues through `next` with every
/// line exactly once, a search past it says so, and only the passages a
/// result shows are issued. A raw PDF cites its pages without
/// `fs.extract`; a document that does not read as its format is counted
/// `unavailable` by search and refused by read, which a search with no
/// match is not.
///
/// # Panics
/// Panics when a unit, citation, reference, cut, or count differs.
#[test]
fn evidence_views_cite_original_units_within_the_result_limit() {
    let max = 1024;
    let policy = (1..=40)
        .map(|line| format!("refund rule {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let workspace = Workspace::materialize(
        vec![
            staged(
                "/inputs/terms.json",
                br#"{"window_days": 30, "notes": ["no refunds on sale items", "gift cards are final"]}"#.to_vec(),
                MediaFormat::Json,
            ),
            staged("/inputs/policy.txt", policy.into_bytes(), MediaFormat::Text),
            staged("/inputs/deck.pdf", sample("sample.pdf"), MediaFormat::Pdf),
            staged("/inputs/broken.pdf", b"not a pdf".to_vec(), MediaFormat::Pdf),
        ],
        HostedLimits {
            tool_result_max_bytes: max,
            ..HostedLimits::default()
        },
        None,
    )
    .expect("materializes");
    let references = EvidenceReferences::new();
    let slot = SlotName::new("evidence").expect("slot");
    let cited = |locator: Locator| Citation {
        slot: slot.clone(),
        locator: Some(locator),
        quote: None,
    };

    let terms = workspace
        .read_evidence("/inputs/terms.json", 0, &references)
        .expect("terms read");
    assert_eq!(terms["next"], Value::Null);
    let mut leaves = BTreeMap::new();
    for unit in terms["units"].as_array().expect("units") {
        let pointer = unit["source"]["locator"]["json_pointer"]
            .as_str()
            .expect("a JSON pointer");
        let resolved = references.resolve(unit["reference"].as_str().expect("reference"));
        assert_eq!(
            resolved,
            Some(cited(Locator::JsonPointer(pointer.to_owned())))
        );
        leaves.insert(pointer.to_owned(), unit["text"].clone());
    }
    assert_eq!(
        leaves,
        BTreeMap::from([
            ("/notes/0".to_owned(), json!("no refunds on sale items")),
            ("/notes/1".to_owned(), json!("gift cards are final")),
            ("/window_days".to_owned(), json!("30")),
        ])
    );

    let mut lines = Vec::new();
    let mut start = 0;
    let mut reads = 0;
    let mut last = String::new();
    loop {
        let read = workspace
            .read_evidence("/inputs/policy.txt", start, &references)
            .expect("policy read");
        assert!(read.to_string().len() <= max, "{}", read.to_string().len());
        for unit in read["units"].as_array().expect("units") {
            let number = unit["source"]["locator"]["lines"]["start"]
                .as_u64()
                .expect("a line");
            let line = u32::try_from(number).expect("line number");
            assert_eq!(unit["text"], format!("refund rule {line}"));
            last = unit["reference"].as_str().expect("reference").to_owned();
            assert_eq!(
                references.resolve(&last),
                Some(cited(Locator::Lines {
                    start: line,
                    end: line
                }))
            );
            lines.push(line);
        }
        reads += 1;
        match read["next"].as_u64() {
            Some(next) => start = usize::try_from(next).expect("index"),
            None => break,
        }
    }
    assert_eq!(
        lines,
        (1..=40).collect::<Vec<u32>>(),
        "every line once, in order"
    );
    assert!(reads > 1, "the read continued through next");
    assert_eq!(
        references.resolve(&following(&last)),
        None,
        "nothing unshown is issued"
    );

    let found = workspace
        .search(
            &evidence_search("refund rule", "/inputs/policy.txt"),
            &references,
        )
        .expect("search");
    assert!(found.to_string().len() <= max);
    assert_eq!(
        (&found["truncated"], &found["unavailable"]),
        (&json!(true), &json!(0))
    );
    let matches = found["matches"].as_array().expect("matches");
    assert!(
        !matches.is_empty() && matches.len() < 40,
        "{}",
        matches.len()
    );
    let shown = matches.last().expect("a match")["reference"]
        .as_str()
        .expect("reference")
        .to_owned();
    assert!(references.resolve(&shown).is_some());
    assert_eq!(
        references.resolve(&following(&shown)),
        None,
        "the cut issues nothing"
    );

    let missed = workspace
        .search(
            &evidence_search("no such text", "/inputs/terms.json"),
            &references,
        )
        .expect("search");
    assert_eq!(
        missed,
        json!({"matches": [], "truncated": false, "unavailable": 0})
    );
    let raw = workspace
        .search(
            &evidence_search("no such text", "/inputs/deck.pdf"),
            &references,
        )
        .expect("search");
    assert_eq!(
        raw,
        json!({"matches": [], "truncated": false, "unavailable": 0}),
        "a raw PDF is searched without fs.extract"
    );
    let deck = workspace
        .read_evidence("/inputs/deck.pdf", 0, &references)
        .expect("deck read");
    let page = &deck["units"][0];
    assert_eq!(page["source"]["locator"], loc(Locator::Page(1)));
    assert_eq!(
        references.resolve(page["reference"].as_str().expect("reference")),
        Some(cited(Locator::Page(1)))
    );
    let skipped = workspace
        .search(
            &evidence_search("no such text", "/inputs/broken.pdf"),
            &references,
        )
        .expect("search");
    assert_eq!(
        skipped,
        json!({"matches": [], "truncated": false, "unavailable": 1})
    );
    assert_eq!(
        refusal(workspace.read_evidence("/inputs/broken.pdf", 0, &references)),
        invalid("evidence_view")
    );
}

/// An evidence search over a tree larger than the walk visits says it is
/// truncated though no match filled the result, and counts only the
/// visited files it skipped; a tree the walk covers is not truncated.
///
/// # Panics
/// Panics when an unvisited file reads as searched or a count differs.
#[test]
fn evidence_search_over_an_unwalked_tree_is_truncated() {
    let workspace = Workspace::materialize(
        Vec::new(),
        HostedLimits {
            tool_result_max_bytes: 1024,
            ..HostedLimits::default()
        },
        None,
    )
    .expect("materializes");
    let walked = workspace.walk_limit();
    for index in 0..walked {
        std::fs::write(workspace.work_dir().join(format!("f{index}.txt")), "").expect("work file");
    }
    let search = || {
        workspace
            .search(
                &evidence_search("needle", "/work"),
                &EvidenceReferences::new(),
            )
            .expect("search")
    };
    assert_eq!(
        search(),
        json!({"matches": [], "truncated": false, "unavailable": walked})
    );
    std::fs::write(workspace.work_dir().join("extra.txt"), "").expect("work file");
    assert_eq!(
        search(),
        json!({"matches": [], "truncated": true, "unavailable": walked})
    );
}

/// An evidence search that cannot hold a file in process memory stops busy,
/// as a read does, rather than counting the file `unavailable`.
///
/// # Panics
/// Panics when the search succeeds or the failure is not a busy stop.
#[test]
fn evidence_search_keeps_host_failures() {
    let mut workspace = open(vec![staged(
        "/inputs/policy.txt",
        b"refunds within 30 days\n".to_vec(),
        MediaFormat::Text,
    )])
    .expect("materializes");
    workspace.memory = Some(ByteLedger::new(1));
    let references = EvidenceReferences::new();
    let read = workspace.read_evidence("/inputs/policy.txt", 0, &references);
    assert!(busy_stop(&read, "memory"), "{read:?}");
    let searched = workspace.search(
        &evidence_search("refunds", "/inputs/policy.txt"),
        &references,
    );
    assert!(busy_stop(&searched, "memory"), "{searched:?}");
}

/// The canonical citation of slot `evidence` at `locator`.
fn evidence_at(locator: Option<Locator>) -> Citation {
    Citation {
        slot: SlotName::new("evidence").expect("slot"),
        locator,
        quote: None,
    }
}

/// The source citation of each unit `read_evidence` returned for `path`.
///
/// # Panics
/// Panics when the read is refused or a source does not decode.
fn sources(workspace: &Workspace, path: &str, references: &EvidenceReferences) -> Vec<Citation> {
    let read = workspace
        .read_evidence(path, 0, references)
        .expect("evidence read");
    read["units"]
        .as_array()
        .expect("units")
        .iter()
        .map(|unit| serde_json::from_value(unit["source"].clone()).expect("a citation"))
        .collect()
}

/// An extracted PDF's evidence view is its original pages: a page-3 passage
/// is cited as the PDF's page 3, never a line of the extraction JSON, whose
/// own locked shape is unchanged. Once `code.run` or `fs.write` changes the
/// output its view is gone while file reads still work, a reference issued
/// before still names page 3, and extracting again to a new path restores a
/// view. Scratch with no original never has one.
///
/// # Panics
/// Panics when a citation, refusal, listing flag, or file read differs.
#[test]
fn extracted_documents_cite_their_original_pages_while_unchanged() {
    let workspace = open(vec![staged(
        "/inputs/policy.pdf",
        sample("three-pages.pdf"),
        MediaFormat::Pdf,
    )])
    .expect("materializes");
    let references = EvidenceReferences::new();
    workspace
        .extract("/inputs/policy.pdf", "/work/policy.json")
        .expect("extracts");
    let output: Value = serde_json::from_slice(
        &std::fs::read(workspace.work_dir().join("policy.json")).expect("output"),
    )
    .expect("JSON output");
    assert_eq!(
        output,
        json!({"format": "pdf", "pages": [
            {"number": 1, "text": "Returns policy overview"},
            {"number": 2, "text": "Shipping times vary by region"},
            {"number": 3, "text": "Refunds are issued within 14 days of approval"},
        ]})
    );
    assert_eq!(
        sources(&workspace, "/work/policy.json", &references),
        (1..=3)
            .map(|page| evidence_at(Some(Locator::Page(page))))
            .collect::<Vec<_>>()
    );
    let found = workspace
        .search(
            &evidence_search("14 days", "/work/policy.json"),
            &references,
        )
        .expect("search");
    let [hit] = found["matches"].as_array().expect("matches").as_slice() else {
        panic!("one match: {found}");
    };
    assert_eq!(
        hit["source"],
        json!({"slot": "evidence", "locator": {"page": 3}})
    );
    let issued = hit["reference"].as_str().expect("reference").to_owned();

    std::fs::write(
        workspace.work_dir().join("policy.json"),
        "{\"edited\": true}\n",
    )
    .expect("code.run edits the output");
    assert_eq!(
        refusal(workspace.read_evidence("/work/policy.json", 0, &references)),
        invalid("evidence_view")
    );
    let read = workspace.read("/work/policy.json", 0).expect("file read");
    assert_eq!(read["units"][0]["text"], "{\"edited\": true}");
    assert_eq!(
        references.resolve(&issued),
        Some(evidence_at(Some(Locator::Page(3))))
    );

    workspace
        .extract("/inputs/policy.pdf", "/work/again.json")
        .expect("extracts again");
    let restored = workspace
        .search(&evidence_search("14 days", "/work/again.json"), &references)
        .expect("search");
    assert_eq!(
        restored["matches"][0]["source"]["locator"],
        json!({"page": 3})
    );
    workspace
        .write("/work/again.json", "{}")
        .expect("fs.write replaces the output");
    assert_eq!(
        refusal(workspace.read_evidence("/work/again.json", 0, &references)),
        invalid("evidence_view")
    );

    workspace
        .write("/work/notes.txt", "Refunds are issued within 14 days\n")
        .expect("scratch");
    assert_eq!(
        refusal(workspace.read_evidence("/work/notes.txt", 0, &references)),
        invalid("evidence_view")
    );
    let listed = workspace.list("/work").expect("list");
    let flags: BTreeMap<String, Value> = listed["files"]
        .as_array()
        .expect("files")
        .iter()
        .map(|file| {
            (
                file["path"].as_str().expect("path").to_owned(),
                file["evidence"].clone(),
            )
        })
        .collect();
    assert_eq!(
        flags,
        BTreeMap::from([
            ("/work/again.json".to_owned(), json!(false)),
            ("/work/notes.txt".to_owned(), json!(false)),
            ("/work/policy.json".to_owned(), json!(false)),
        ])
    );
}

/// Extracted slides cite their slide, and extracted DOCX and XLSX text cite
/// the canonical extraction pointers citation validation accepts for the
/// original, each under the document's own slot.
///
/// # Panics
/// Panics when a document's view cites another kind of location.
#[test]
fn extracted_office_documents_cite_their_original_coordinates() {
    let workspace = open(vec![
        staged(
            "/inputs/deck.pptx",
            sample("sample.pptx"),
            MediaFormat::Pptx,
        ),
        staged(
            "/inputs/memo.docx",
            sample("sample.docx"),
            MediaFormat::Docx,
        ),
        staged(
            "/inputs/sheet.xlsx",
            sample("sample.xlsx"),
            MediaFormat::Xlsx,
        ),
    ])
    .expect("materializes");
    let references = EvidenceReferences::new();
    for (input, output, format) in [
        ("/inputs/deck.pptx", "/work/deck.json", MediaFormat::Pptx),
        ("/inputs/memo.docx", "/work/memo.json", MediaFormat::Docx),
        ("/inputs/sheet.xlsx", "/work/sheet.json", MediaFormat::Xlsx),
    ] {
        workspace.extract(input, output).expect("extracts");
        let bytes = std::fs::read(workspace.host(input).expect("host")).expect("input");
        let mut expected = Units::new(workspace.projection_charge());
        expected
            .document(
                &Extraction::new(&HostedLimits::default().extract())
                    .run(&bytes, format)
                    .expect("extracts"),
                &bytes,
            )
            .expect("projects Office units");
        assert!(!expected.items().is_empty(), "{input}");
        assert_eq!(
            sources(&workspace, output, &references),
            expected
                .into_parts()
                .0
                .into_iter()
                .map(|(locator, _)| evidence_at(Some(locator)))
                .collect::<Vec<_>>(),
            "{input}"
        );
    }
    assert!(
        sources(&workspace, "/work/deck.json", &references)
            .iter()
            .all(|citation| matches!(citation.locator, Some(Locator::Slide(_))))
    );
}

/// A file holding a value selected from a JSON slot cites that value's
/// leaves under the selection's pointer in the slot and shows nothing of
/// the slot beyond it; a file derived at no known coordinate offers only
/// its whole source.
///
/// # Panics
/// Panics when a pointer misses the selection, a sibling shows, or a
/// derived file cites a location.
#[test]
fn selected_and_derived_json_keep_honest_coordinates() {
    let mut workspace = open(vec![
        staged(
            "/inputs/notes/n07.json",
            br#"{"amount": 120, "memo": "over the limit"}"#.to_vec(),
            MediaFormat::Json,
        ),
        staged(
            "/inputs/summary.json",
            br#"{"hits": ["n07"]}"#.to_vec(),
            MediaFormat::Json,
        ),
    ])
    .expect("materializes");
    let selected = workspace
        .inputs
        .get_mut("/inputs/notes/n07.json")
        .expect("input");
    selected.origin = Origin::Selected("/notes/n07".to_owned());
    workspace
        .inputs
        .get_mut("/inputs/summary.json")
        .expect("input")
        .origin = Origin::Derived;
    let references = EvidenceReferences::new();

    let read = workspace
        .read_evidence("/inputs/notes/n07.json", 0, &references)
        .expect("evidence read");
    let units: BTreeMap<String, Value> = read["units"]
        .as_array()
        .expect("units")
        .iter()
        .map(|unit| {
            let pointer = unit["source"]["locator"]["json_pointer"]
                .as_str()
                .expect("pointer");
            (pointer.to_owned(), unit["text"].clone())
        })
        .collect();
    assert_eq!(
        units,
        BTreeMap::from([
            ("/notes/n07/amount".to_owned(), json!("120")),
            ("/notes/n07/memo".to_owned(), json!("over the limit")),
        ])
    );
    assert_eq!(
        sources(&workspace, "/inputs/summary.json", &references),
        [evidence_at(None)]
    );
}

/// A document whose format nothing declared, such as an uploaded Artifact
/// file with no content type, still extracts by its extension, and its
/// pages stay searchable, but each cites only the whole source: citation
/// validation cannot read its pages, so no page of it can be cited.
///
/// # Panics
/// Panics when the view cites a page of an undeclared document.
#[test]
fn an_undeclared_document_offers_only_its_whole_source() {
    let workspace = open(vec![Staged {
        format: None,
        ..staged(
            "/inputs/policy.pdf",
            sample("three-pages.pdf"),
            MediaFormat::Pdf,
        )
    }])
    .expect("materializes");
    workspace
        .extract("/inputs/policy.pdf", "/work/policy.json")
        .expect("extracts by extension");
    assert_eq!(
        sources(&workspace, "/work/policy.json", &EvidenceReferences::new()),
        [evidence_at(None), evidence_at(None), evidence_at(None)]
    );
}

/// Many leaves under one escaped key expand into distinct original pointers.
/// A failed view releases its work and a retry keeps its charge through the last reader.
///
/// # Panics
/// Panics if expansion escapes admission, changes coordinates or leaks memory.
#[test]
fn expanded_pointers_hold_memory_through_the_last_reader() {
    let key = "a~/".repeat(256);
    let bytes = serde_json::to_vec(&json!({(key): vec![7;512]})).expect("JSON fixture");
    let path = "/inputs/items.json";
    let mut workspace = open(vec![staged(path, bytes, MediaFormat::Json)]).expect("materializes");
    let memory = ByteLedger::new(2 << 20);
    workspace.memory = Some(memory.clone());
    let pressure = memory
        .try_charge(memory.available() - (128 << 10))
        .expect("pressure");
    let refused = workspace.units_of(path).map(|_| json!(null));
    assert!(busy_stop(&refused, "memory"), "{refused:?}");
    assert_eq!(memory.used(), pressure.bytes());
    drop(pressure);
    let view = workspace.evidence(path).expect("fits on retry");
    assert_eq!(view.len(), 512);
    let token = "a~0~1".repeat(256);
    assert_eq!(
        view[511].0.locator,
        Some(Locator::JsonPointer(format!("/{token}/511")))
    );
    let held = memory.used();
    assert!(held >= (512 * token.len()) as u64);
    let reader = Arc::clone(&view);
    drop(view);
    assert_eq!(memory.used(), held);
    drop(reader);
    assert_eq!(memory.used(), 0);
}

/// An `/inputs` file's materialized evidence units, ordinary lines and a
/// selected JSON value's leaves alike, hold process memory for their
/// representation, more than the file's bytes, until the caller drops
/// them: a second materialization the rest of the ledger cannot hold stops
/// busy, and dropping the first restores the room. Selected leaves keep
/// their coordinates in the original value.
///
/// # Panics
/// Panics when retained units hold nothing, hold only the file's bytes,
/// outlive their release, or lose their coordinates.
#[test]
fn input_units_stay_charged_until_released() {
    let policy = (1..=20)
        .map(|line| format!("rule {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let note = br#"{"amount": 120, "memo": "over the limit"}"#;
    let mut workspace = open(vec![
        staged(
            "/inputs/policy.txt",
            policy.clone().into_bytes(),
            MediaFormat::Text,
        ),
        staged("/inputs/notes/n07.json", note.to_vec(), MediaFormat::Json),
    ])
    .expect("materializes");
    workspace
        .inputs
        .get_mut("/inputs/notes/n07.json")
        .expect("input")
        .origin = Origin::Selected("/notes/n07".to_owned());
    for (path, size) in [
        ("/inputs/policy.txt", policy.len()),
        ("/inputs/notes/n07.json", note.len()),
    ] {
        let memory = ByteLedger::new(1 << 20);
        workspace.memory = Some(memory.clone());
        let units = workspace
            .units_of(path)
            .expect("materializes")
            .expect("an evidence view");
        let held = memory.used();
        assert!(held > size as u64, "{path}: {held} held for {size} bytes");
        drop(units);
        assert_eq!(memory.used(), 0, "{path}: released with its units");

        let memory = ByteLedger::new(2 * held - 1);
        workspace.memory = Some(memory.clone());
        let first = workspace
            .units_of(path)
            .expect("materializes")
            .expect("an evidence view");
        assert_eq!(memory.used(), held, "{path}: held while retained");
        let second = workspace.units_of(path).map(|_| json!(null));
        assert!(busy_stop(&second, "memory"), "{path}: {second:?}");
        drop(first);
        workspace
            .units_of(path)
            .expect("the released room admits it")
            .expect("an evidence view");
        assert_eq!(memory.used(), 0);
    }
    let leaves: Vec<_> = workspace
        .units_of("/inputs/notes/n07.json")
        .expect("materializes")
        .expect("an evidence view")
        .iter()
        .map(|(citation, text)| (citation.locator.clone(), text.clone()))
        .collect();
    assert_eq!(
        leaves,
        [
            (
                Some(Locator::JsonPointer("/notes/n07/amount".to_owned())),
                "120".to_owned()
            ),
            (
                Some(Locator::JsonPointer("/notes/n07/memo".to_owned())),
                "over the limit".to_owned()
            ),
        ]
    );
}

/// Every reference an attempt issues holds process memory until the
/// attempt's workspace is released, so repeated evidence reads cannot grow
/// the reference collection past the ledger: once it is full, the next
/// read stops busy, as any other admission failure does.
///
/// # Panics
/// Panics when issued references hold nothing, outlive the workspace, or
/// grow past a full ledger.
#[test]
fn issued_references_are_charged_until_the_attempt_ends() {
    let mut workspace = open(vec![staged(
        "/inputs/policy.txt",
        b"refunds within 30 days\n".to_vec(),
        MediaFormat::Text,
    )])
    .expect("materializes");
    let memory = ByteLedger::new(1 << 20);
    workspace.memory = Some(memory.clone());
    let references = EvidenceReferences::new();

    workspace
        .read_evidence("/inputs/policy.txt", 0, &references)
        .expect("evidence read");
    let one = memory.used();
    assert!(one > 0, "an issued reference holds memory");
    workspace
        .read_evidence("/inputs/policy.txt", 0, &references)
        .expect("evidence read");
    assert_eq!(memory.used(), 2 * one, "each issued reference is charged");
    drop(workspace);
    assert_eq!(
        memory.used(),
        0,
        "the attempt's end releases its references"
    );

    let mut workspace = open(vec![staged(
        "/inputs/policy.txt",
        b"refunds within 30 days\n".to_vec(),
        MediaFormat::Text,
    )])
    .expect("materializes");
    let sizing = ByteLedger::new(1 << 20);
    workspace.memory = Some(sizing.clone());
    let units = workspace
        .units_of("/inputs/policy.txt")
        .expect("materializes")
        .expect("an evidence view");
    let held = sizing.used();
    drop(units);
    // A read holds its 23 source bytes, then its units while it issues; the
    // second read's units fit beside the first reference, its own do not.
    assert!(one > 23, "a reference outweighs the source bytes: {one}");
    let full = ByteLedger::new(23 + held + one);
    workspace.memory = Some(full.clone());
    workspace
        .read_evidence("/inputs/policy.txt", 0, &references)
        .expect("room for one reference");
    let refused = workspace.read_evidence("/inputs/policy.txt", 0, &references);
    assert!(busy_stop(&refused, "memory"), "{refused:?}");
    assert_eq!(full.used(), one, "the refused read issued nothing");
}

/// A download lands only as a new `/work` file within the `/work` budget:
/// its bytes stage outside every mount and appear by a no-clobber rename,
/// so a staging that is refused, cancelled, or dropped unverified leaves no
/// file at the destination and nothing under the workspace root. A placed
/// copy names its original only while its bytes keep the placed digest.
///
/// # Panics
/// Panics when a refused destination is accepted, a dropped staging leaves
/// a file, a placement overwrites, or a changed copy keeps its original.
#[test]
fn downloads_stage_outside_mounts_and_place_only_new_work_files() {
    let limits = HostedLimits {
        work_write_max_bytes: 16,
        ..HostedLimits::default()
    };
    let workspace = Workspace::materialize(
        vec![staged(
            "/inputs/a.txt",
            b"input".to_vec(),
            MediaFormat::Text,
        )],
        limits,
        None,
    )
    .expect("workspace");
    let begin = |path: &str, size: u64| workspace.begin_download(path, size).map(|_| Value::Null);
    for path in [
        "/inputs/a.txt",
        "/inputs/new.txt",
        "/work/../inputs/a.txt",
        "/work/../../escape.txt",
        "/work/./x",
        "/etc/x",
        "/work",
    ] {
        assert_eq!(refusal(begin(path, 1)), invalid("output_path"), "{path}");
    }
    assert_eq!(
        refusal(begin("/work/deep/big.bin", 17)),
        invalid("work_budget")
    );
    assert!(
        !workspace.work_dir().join("deep").exists(),
        "a refused download creates no parent"
    );
    let outside = tempfile::tempdir().expect("outside");
    std::os::unix::fs::symlink(outside.path(), workspace.work_dir().join("escape")).expect("link");
    assert_eq!(
        refusal(begin("/work/escape/x.bin", 1)),
        invalid("output_path")
    );

    let root_entries = || {
        std::fs::read_dir(workspace.inputs_dir().parent().expect("root"))
            .expect("root")
            .count()
    };
    let before = root_entries();
    let (target, staged_copy) = workspace
        .begin_download("/work/cancelled.bin", 5)
        .expect("admitted");
    assert!(!staged_copy.starts_with(workspace.work_dir()));
    assert!(!staged_copy.starts_with(workspace.inputs_dir()));
    std::fs::write(&staged_copy, b"parti").expect("partial bytes");
    drop(staged_copy);
    assert!(!target.exists(), "a dropped staging is never placed");
    assert_eq!(root_entries(), before, "a dropped staging leaves nothing");

    let original: ArtifactFileRef = serde_json::from_value(json!({
        "card": {"kind": "Artifact", "name": "outputs", "version": "1.0.0"},
        "path": "notes.txt",
    }))
    .expect("original");
    let digest = Sha256Hex::digest(b"alpha");
    let (target, staged_copy) = workspace
        .begin_download("/work/copy/notes.txt", 5)
        .expect("admitted");
    std::fs::write(&staged_copy, b"alpha").expect("verified bytes");
    let (raced, raced_copy) = workspace
        .begin_download("/work/copy/notes.txt", 5)
        .expect("not yet placed");
    std::fs::write(&raced_copy, b"alpha").expect("raced bytes");
    workspace
        .place_download(
            staged_copy,
            &target,
            "/work/copy/notes.txt",
            digest,
            original.clone(),
        )
        .expect("placed");
    assert_eq!(
        refusal(
            workspace
                .place_download(
                    raced_copy,
                    &raced,
                    "/work/copy/notes.txt",
                    digest,
                    original.clone()
                )
                .map(|()| Value::Null)
        ),
        invalid("output_exists"),
        "a placement never replaces a file"
    );
    assert_eq!(std::fs::read(&target).expect("placed"), b"alpha");
    assert_eq!(root_entries(), before, "the refused placement left nothing");
    assert_eq!(
        workspace.downloaded("/work/copy/notes.txt", &digest),
        Some(original)
    );
    assert_eq!(
        workspace.downloaded("/work/copy/notes.txt", &Sha256Hex::digest(b"alphA")),
        None,
        "changed bytes are no longer the original"
    );
    assert_eq!(
        refusal(begin("/work/copy/notes.txt", 1)),
        invalid("output_exists")
    );
}

/// A cancelled blocking write admission keeps the `/work` writer turn until
/// its worker completes, preventing an already waiting sibling writer from
/// entering early and having its larger reservation shrunk.
///
/// # Panics
/// Panics when a waiting writer acquires before the cancelled worker finishes,
/// a cancelled admission leaves output, a larger write loses its scratch
/// charge while outstanding, or cleanup fails to return scratch.
#[tokio::test]
async fn cancelled_write_admission_keeps_writer_turn_until_worker_finishes() {
    use futures_util::FutureExt as _;

    let scratch_dir = tempfile::tempdir().expect("scratch dir");
    let ledger = ByteLedger::new(300);
    let limits = HostedLimits {
        work_write_max_bytes: 200,
        scratch_max_bytes: 300,
        ..HostedLimits::default()
    };
    let workspace = Arc::new(
        Workspace::materialize(
            vec![staged("/inputs/a.txt", vec![b'x'; 50], MediaFormat::Text)],
            limits,
            ScratchRoot {
                dir: scratch_dir.path().to_path_buf(),
                ledger: ledger.clone(),
            },
        )
        .expect("workspace"),
    );
    assert_eq!(ledger.used(), 50, "inputs are charged on materialize");

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let first = workspace.writer().await;
    let waiter = tokio::task::spawn_blocking(move || {
        first.admit(|writer| {
            entered_tx.send(()).expect("test awaits worker entry");
            release_rx.recv().expect("test releases worker");
            writer.begin_download("/work/cancelled.bin", 1)
        })
    });
    entered_rx.await.expect("worker entered admission");

    let mut waiting = Box::pin(workspace.writer());
    assert!(
        waiting.as_mut().now_or_never().is_none(),
        "second writer queues"
    );
    drop(waiter);
    assert!(
        waiting.as_mut().now_or_never().is_none(),
        "cancelled worker still owns admission"
    );
    assert_eq!(ledger.used(), 50);

    release_tx.send(()).expect("release cancelled worker");
    let second = waiting.await;
    assert!(!workspace.work_dir().join("cancelled.bin").exists());
    assert_eq!(ledger.used(), 51, "cancelled worker finished admission");

    let ((target, staged_copy), second) = second
        .begin_download("/work/large.bin", 120)
        .expect("large admission succeeds");
    assert_eq!(
        ledger.used(),
        170,
        "outstanding bytes are charged before placement"
    );
    assert!(
        workspace.writer().now_or_never().is_none(),
        "placement retains the turn"
    );
    let payload = vec![b'b'; 120];
    std::fs::write(&staged_copy, &payload).expect("write staged bytes");
    let original: ArtifactFileRef = serde_json::from_value(json!({
        "card": {"kind": "Artifact", "name": "outputs", "version": "1.0.0"},
        "path": "large.bin",
    }))
    .expect("original");
    second
        .place_download(
            staged_copy,
            &target,
            "/work/large.bin",
            Sha256Hex::digest(&payload),
            original,
        )
        .expect("placement succeeds");
    drop(second);
    assert_eq!(std::fs::read(target).expect("read placed file"), payload);
    assert_eq!(ledger.used(), 170);

    let python = workspace
        .writer()
        .await
        .admit_write(10)
        .expect("Python admission");
    assert_eq!(ledger.used(), 180);
    assert!(
        workspace.writer().now_or_never().is_none(),
        "mount handling retains the turn"
    );
    drop(python);
    assert!(workspace.writer().now_or_never().is_some());
    drop(workspace);
    assert_eq!(ledger.used(), 0, "cleanup returns scratch");
}
