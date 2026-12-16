//! Exact locked outputs for every extractable format, located units, and
//! refusals.

use std::io::Write as _;

use lopdf::content::{Content, Operation};
use lopdf::{Document, Object, Stream, dictionary};
use serde_json::json;
use zip::write::SimpleFileOptions;

use super::*;
use serde_json::Value;

/// Project an extracted fixture with room for every unit.
///
/// # Panics
/// Panics when a fixture exceeds the test ledger.
pub(crate) fn units(output: &ExtractOutput, source: &[u8]) -> Vec<(Locator, String)> {
    let mut list =
        crate::Units::new(wyrd_runtime::resources::ByteLedger::new(u64::MAX).empty_charge());
    list.document(output, source).expect("fixture fits");
    list.into_parts().0
}

/// Collect actual lines for location assertions.
pub(crate) fn lines(text: &str) -> Vec<(Locator, String)> {
    crate::lines(text)
        .map(|(locator, line)| (locator, line.to_owned()))
        .collect()
}

/// A stored zip container holding `parts`.
///
/// # Panics
/// Panics when the in-memory zip cannot be written.
pub(crate) fn ooxml(parts: &[(&str, &str)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, body) in parts {
        writer
            .start_file(
                *name,
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
            )
            .expect("start part");
        writer.write_all(body.as_bytes()).expect("write part");
    }
    writer.finish().expect("finish zip").into_inner()
}

/// A PDF whose pages show `texts`, an empty text drawing nothing.
///
/// # Panics
/// Panics when the in-memory document cannot be encoded.
pub(crate) fn pdf(texts: &[&str]) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Courier",
    });
    let resources_id = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => font_id } });
    let mut kids = Vec::new();
    for text in texts {
        let mut operations = Vec::new();
        if !text.is_empty() {
            operations = vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 600.into()]),
                Operation::new("Tj", vec![Object::string_literal(*text)]),
                Operation::new("ET", vec![]),
            ];
        }
        let content = Content { operations }.encode().expect("encode content");
        let content_id = doc.add_object(Stream::new(dictionary! {}, content));
        kids.push(
            doc.add_object(dictionary! {
                "Type" => "Page", "Parent" => pages_id, "Contents" => content_id,
            })
            .into(),
        );
    }
    let count = i64::try_from(kids.len()).expect("page count");
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => kids, "Count" => count, "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("save pdf");
    bytes
}

/// A two-slide deck: a titled slide with body text, a merged table, and
/// notes, then an untitled empty slide.
///
/// # Panics
/// Panics when the in-memory zip cannot be written.
pub(crate) fn pptx() -> Vec<u8> {
    /// The namespace declarations every slide part carries.
    const P: &str = r#"xmlns:p="p" xmlns:a="a" xmlns:r="r""#;
    ooxml(&[
        (
            "ppt/presentation.xml",
            &format!(
                r#"<p:presentation {P}><p:sldIdLst><p:sldId id="257" r:id="rId3"/><p:sldId id="256" r:id="rId2"/></p:sldIdLst></p:presentation>"#
            ),
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            r#"<Relationships><Relationship Id="rId2" Target="slides/slide2.xml"/><Relationship Id="rId3" Target="slides/slide1.xml"/></Relationships>"#,
        ),
        (
            "ppt/slides/slide1.xml",
            &format!(
                r#"<p:sld {P}><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Q3 &amp; refunds</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Refunds</a:t></a:r><a:r><a:t> rose</a:t></a:r></a:p><a:p/><a:p><a:r><a:t>Second</a:t></a:r></a:p></p:txBody></p:sp>
<p:graphicFrame><a:graphic><a:graphicData><a:tbl>
<a:tr><a:tc gridSpan="2"><a:txBody><a:p><a:r><a:t>Window</a:t></a:r></a:p></a:txBody></a:tc><a:tc hMerge="1"><a:txBody><a:p><a:r><a:t>hidden</a:t></a:r></a:p></a:txBody></a:tc></a:tr>
<a:tr><a:tc><a:txBody><a:p><a:r><a:t>Standard</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>30</a:t></a:r></a:p></a:txBody></a:tc></a:tr>
</a:tbl></a:graphicData></a:graphic></p:graphicFrame>
</p:spTree></p:cSld></p:sld>"#
            ),
        ),
        (
            "ppt/slides/_rels/slide1.xml.rels",
            r#"<Relationships><Relationship Id="rId1" Target="../notesSlides/notesSlide1.xml"/></Relationships>"#,
        ),
        (
            "ppt/notesSlides/notesSlide1.xml",
            &format!(
                r#"<p:notes {P}><p:cSld><p:spTree><p:sp><p:nvSpPr><p:nvPr><p:ph type="sldImg"/></p:nvPr></p:nvSpPr></p:sp><p:sp><p:nvSpPr><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Say 30 days</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#
            ),
        ),
        (
            "ppt/slides/slide2.xml",
            &format!(r"<p:sld {P}><p:cSld><p:spTree/></p:cSld></p:sld>"),
        ),
    ])
}

/// A document with a styled heading, a merged table, a content control, and
/// an empty paragraph.
///
/// # Panics
/// Panics when the in-memory zip cannot be written.
pub(crate) fn docx() -> Vec<u8> {
    ooxml(&[(
        "word/document.xml",
        r#"<w:document xmlns:w="w"><w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Refund policy</w:t></w:r></w:p>
<w:tbl>
<w:tr><w:tc><w:tcPr><w:gridSpan w:val="2"/></w:tcPr><w:p><w:r><w:t>Window</w:t></w:r></w:p></w:tc><w:tc><w:tcPr><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>Days</w:t></w:r></w:p></w:tc></w:tr>
<w:tr><w:tc><w:p><w:r><w:t>Standard</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>EU</w:t></w:r></w:p></w:tc><w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p/></w:tc></w:tr>
</w:tbl>
<w:sdt><w:sdtContent><w:p><w:r><w:t>Tab</w:t><w:tab/><w:t>bed</w:t><w:br/><w:t>line</w:t></w:r></w:p></w:sdtContent></w:sdt>
<w:p/>
<w:sectPr/>
</w:body></w:document>"#,
    )])
}

/// A sparse workbook: strings, a number, a formula error, a boolean, a
/// cached formula result, and a serial date, on two sheets.
///
/// # Panics
/// Panics when the in-memory zip cannot be written.
pub(crate) fn xlsx() -> Vec<u8> {
    /// The SpreadsheetML namespace declarations every sheet part carries.
    const NS: &str = r#"xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;
    ooxml(&[
        (
            "[Content_Types].xml",
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
        ),
        (
            "xl/workbook.xml",
            &format!(
                r#"<workbook {NS}><sheets><sheet name="Refunds" sheetId="1" r:id="rId1"/><sheet name="Empty" sheetId="2" r:id="rId2"/></sheets></workbook>"#
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#,
        ),
        (
            "xl/worksheets/sheet1.xml",
            &format!(
                r#"<worksheet {NS}><sheetData>
<row r="1"><c r="A1" t="inlineStr"><is><t>Days</t></is></c></row>
<row r="2"><c r="B2"><v>30</v></c></row>
<row r="3"><c r="C3" t="e"><f>1/0</f><v>#DIV/0!</v></c></row>
<row r="4"><c r="D4" t="b"><v>1</v></c><c r="F4"><f>SUM(1,2)</f><v>3</v></c></row>
<row r="5"><c r="E5"><v>45000.5</v></c></row>
</sheetData></worksheet>"#
            ),
        ),
        (
            "xl/worksheets/sheet2.xml",
            &format!(r"<worksheet {NS}><sheetData/></worksheet>"),
        ),
    ])
}

/// Extract under default limits.
///
/// # Errors
/// Returns the extractor's [`ExtractError`] for refused or malformed input.
fn extract(bytes: &[u8], format: MediaFormat) -> Result<ExtractOutput, ExtractError> {
    Extraction::new(&ExtractLimits::default()).run(bytes, format)
}

/// The JSON of a successful extraction.
///
/// # Panics
/// Panics when extraction fails.
fn extracted(bytes: &[u8], format: MediaFormat) -> Value {
    serde_json::to_value(extract(bytes, format).expect("extracts")).expect("serializes")
}

/// PDF text is per page, one-based, with empty pages kept as `""`.
///
/// # Panics
/// Panics when the output differs.
#[test]
fn pdf_extracts_pages() {
    assert_eq!(
        extracted(&pdf(&["Refunds within 30 days", ""]), MediaFormat::Pdf),
        json!({"format":"pdf","pages":[{"number":1,"text":"Refunds within 30 days"},{"number":2,"text":""}]})
    );
}

/// PPTX slides follow presentation order, separate the title, keep merged
/// table positions as `""`, and read body-placeholder notes.
///
/// # Panics
/// Panics when the output differs.
#[test]
fn pptx_extracts_slides() {
    assert_eq!(
        extracted(&pptx(), MediaFormat::Pptx),
        json!({"format":"pptx","slides":[
            {"number":1,"title":"Q3 & refunds","paragraphs":["Refunds rose","Second"],"tables":[{"rows":[["Window",""],["Standard","30"]]}],"notes":"Say 30 days"},
            {"number":2,"title":null,"paragraphs":[],"tables":[],"notes":""}
        ]})
    );
}

/// DOCX blocks keep body order, style IDs, content-control paragraphs,
/// tabs and breaks, empty paragraphs, and merged-cell blanks.
///
/// # Panics
/// Panics when the output differs.
#[test]
fn docx_extracts_ordered_blocks() {
    assert_eq!(
        extracted(&docx(), MediaFormat::Docx),
        json!({"format":"docx","blocks":[
            {"kind":"paragraph","text":"Refund policy","style":"Heading1"},
            {"kind":"table","rows":[["Window","","Days"],["Standard","EU",""]]},
            {"kind":"paragraph","text":"Tab\tbed\nline","style":null},
            {"kind":"paragraph","text":"","style":null}
        ]})
    );
}

/// XLSX cells keep sheet order, sparse addresses, cached formula results,
/// error cells as `null` values, and serial dates as numbers.
///
/// # Panics
/// Panics when the output differs.
#[test]
fn xlsx_extracts_sparse_cells() {
    assert_eq!(
        extracted(&xlsx(), MediaFormat::Xlsx),
        json!({"format":"xlsx","sheets":[
            {"name":"Refunds","cells":[
                {"address":"A1","value":"Days","formula":null,"error":null},
                {"address":"B2","value":30,"formula":null,"error":null},
                {"address":"C3","value":null,"formula":"=1/0","error":"#DIV/0!"},
                {"address":"D4","value":true,"formula":null,"error":null},
                {"address":"F4","value":3,"formula":"=SUM(1,2)","error":null},
                {"address":"E5","value":45000.5,"formula":null,"error":null}
            ]},
            {"name":"Empty","cells":[]}
        ]})
    );
}

/// CSV keeps every row with no header or type inference; JSON keeps the
/// parsed value; text formats keep source text, including empty text.
///
/// # Panics
/// Panics when an output differs.
#[test]
fn text_formats_keep_source() {
    assert_eq!(
        extracted(b"a,b\n1,\"x,y\"\n3\n", MediaFormat::Csv),
        json!({"format":"csv","rows":[["a","b"],["1","x,y"],["3"]]})
    );
    assert_eq!(
        extracted(br#"{"nested":[1,null]}"#, MediaFormat::Json),
        json!({"format":"json","value":{"nested":[1,null]}})
    );
    assert_eq!(
        extracted(b"", MediaFormat::Text),
        json!({"format":"text","text":""})
    );
    assert_eq!(
        extracted(b"# Title", MediaFormat::Markdown),
        json!({"format":"markdown","text":"# Title"})
    );
    assert_eq!(
        extracted(b"<p>x</p>", MediaFormat::Html),
        json!({"format":"html","text":"<p>x</p>"})
    );
}

/// Units locate pages, slides, lines, and canonical JSON pointers.
///
/// # Panics
/// Panics when a unit is missing.
#[test]
fn units_locate_extracted_text() {
    let docx = extract(&docx(), MediaFormat::Docx).expect("docx");
    let located = units(&docx, b"");
    assert!(located.contains(&(
        Locator::JsonPointer("/blocks/0/text".to_owned()),
        "Refund policy".to_owned()
    )));
    assert!(located.contains(&(
        Locator::JsonPointer("/blocks/1/rows/1/1".to_owned()),
        "EU".to_owned()
    )));
    let xlsx = extract(&xlsx(), MediaFormat::Xlsx).expect("xlsx");
    assert!(units(&xlsx, b"").contains(&(
        Locator::JsonPointer("/sheets/0/cells/1/value".to_owned()),
        "30".to_owned()
    )));
    let pptx = extract(&pptx(), MediaFormat::Pptx).expect("pptx");
    assert_eq!(units(&pptx, b"")[1], (Locator::Slide(2), String::new()));
    let text = b"one\ntwo";
    let lines = units(&extract(text, MediaFormat::Text).expect("text"), text);
    assert_eq!(
        lines[1],
        (Locator::Lines { start: 2, end: 2 }, "two".to_owned())
    );
}

/// Null, empty, and empty-container values are citable locations, in plain
/// JSON and in canonical Office output; absent members and indices are not.
///
/// # Panics
/// Panics when an existing empty location is rejected or a missing one is
/// accepted.
#[test]
fn empty_values_are_locations() {
    let json = br#"{"answer":null,"comment":"","items":[],"meta":{}}"#;
    let located = units(&extract(json, MediaFormat::Json).expect("json"), json);
    for pointer in ["", "/answer", "/comment", "/items", "/meta"] {
        assert!(
            locates(&located, &Locator::JsonPointer(pointer.to_owned())),
            "{pointer:?}"
        );
    }
    for pointer in ["/missing", "/items/0", "/meta/key"] {
        assert!(
            !locates(&located, &Locator::JsonPointer(pointer.to_owned())),
            "{pointer:?}"
        );
    }
    let empty = b"{}";
    let root = units(&extract(empty, MediaFormat::Json).expect("json"), empty);
    assert!(locates(&root, &Locator::JsonPointer(String::new())));

    let docx = units(&extract(&docx(), MediaFormat::Docx).expect("docx"), b"");
    for pointer in ["/blocks/3/text", "/blocks/1/rows/0/1"] {
        assert!(
            locates(&docx, &Locator::JsonPointer(pointer.to_owned())),
            "{pointer:?}"
        );
    }
    assert!(!locates(
        &docx,
        &Locator::JsonPointer("/blocks/3/style".to_owned())
    ));
    let xlsx = units(&extract(&xlsx(), MediaFormat::Xlsx).expect("xlsx"), b"");
    for pointer in ["/sheets/0/cells/2/value", "/sheets/1/cells"] {
        assert!(
            locates(&xlsx, &Locator::JsonPointer(pointer.to_owned())),
            "{pointer:?}"
        );
    }
}

/// A tiny DOCX whose merged-cell spans exceed Word's column limit, are zero,
/// or are not numbers is refused before any covered cell is allocated.
///
/// # Panics
/// Panics when a malformed span is expanded.
#[test]
fn docx_refuses_impossible_spans() {
    for span in ["18446744073709551615", "0", "x", "64"] {
        let bytes = ooxml(&[(
            "word/document.xml",
            &format!(
                r#"<w:document xmlns:w="w"><w:body><w:tbl><w:tr><w:tc><w:tcPr><w:gridSpan w:val="{span}"/></w:tcPr><w:p/></w:tc></w:tr></w:tbl></w:body></w:document>"#
            ),
        )]);
        assert!(extract(&bytes, MediaFormat::Docx).is_err(), "{span}");
    }
    let row: String = (0..2)
        .map(|_| r#"<w:tc><w:tcPr><w:gridSpan w:val="32"/></w:tcPr><w:p/></w:tc>"#)
        .collect();
    let bytes = ooxml(&[(
        "word/document.xml",
        &format!(
            r#"<w:document xmlns:w="w"><w:body><w:tbl><w:tr>{row}</w:tr></w:tbl></w:body></w:document>"#
        ),
    )]);
    assert!(extract(&bytes, MediaFormat::Docx).is_err());
}

/// Legacy Office, images, archives, and bytes of the wrong format are
/// refused as terminal.
///
/// # Panics
/// Panics when a refusal is accepted.
#[test]
fn unsupported_and_wrong_formats_are_refused() {
    for (bytes, format) in [
        (&b"x"[..], MediaFormat::Doc),
        (b"x", MediaFormat::Png),
        (b"x", MediaFormat::Zip),
        (b"not a pdf", MediaFormat::Pdf),
        (b"not a zip", MediaFormat::Docx),
        (b"{", MediaFormat::Json),
        (b"\xff", MediaFormat::Text),
    ] {
        assert!(extract(bytes, format).is_err(), "{format}");
    }
}

/// A short CSV with many empty fields needs more memory than its text.
/// Refusing the wide row must release the first row but keep the source
/// charged so the caller can retry the same document after pressure lifts.
///
/// # Panics
/// Panics if pressure becomes a document refusal or a charge leaks.
#[test]
fn ledger_refusal_returns_partial_output_and_preserves_the_source_charge() {
    let bytes = format!("header\n{}end", ",".repeat(512));
    let limits = ExtractLimits::default();
    let ledger = wyrd_runtime::resources::ByteLedger::new(32_768);
    let mut memory = ledger.try_charge(bytes.len() as u64).expect("source fits");
    let pressure = ledger
        .try_charge(30_720)
        .expect("leave room for one narrow row");
    let before = ledger.used();
    let result =
        Extraction::charged(&limits, &mut memory).run_charged(bytes.as_bytes(), MediaFormat::Csv);
    assert!(result.is_err(), "the wide row needs more capacity");
    assert_eq!(ledger.used(), before);

    drop(pressure);
    let output = Extraction::charged(&limits, &mut memory)
        .run_charged(bytes.as_bytes(), MediaFormat::Csv)
        .expect("process memory recovered")
        .expect("the CSV is valid");
    let ExtractOutput::Csv { rows } = output else {
        panic!("a CSV should extract as rows");
    };
    assert_eq!(rows[1].len(), 513);
    assert_eq!(rows[1][512], "end");
    assert!(
        memory.bytes() >= bytes.len() as u64 + std::mem::size_of_val(rows[1].as_slice()) as u64
    );
    drop(rows);
    drop(memory);
    assert_eq!(ledger.used(), 0);
}

/// Page, text, entry, and ratio limits refuse extraction.
///
/// # Panics
/// Panics when a document over a limit is extracted.
#[test]
fn limits_refuse_extraction() {
    let pages = ExtractLimits {
        extract_max_pages: 1,
        ..ExtractLimits::default()
    };
    assert!(
        Extraction::new(&pages)
            .run(&pdf(&["a", "b"]), MediaFormat::Pdf)
            .is_err()
    );
    assert!(
        Extraction::new(&pages)
            .run(&pptx(), MediaFormat::Pptx)
            .is_err()
    );
    let text = ExtractLimits {
        extract_text_max_bytes: 3,
        ..ExtractLimits::default()
    };
    assert!(
        Extraction::new(&text)
            .run(b"four", MediaFormat::Text)
            .is_err()
    );
    let entries = ExtractLimits {
        archive_max_entries: 2,
        ..ExtractLimits::default()
    };
    assert!(
        Extraction::new(&entries)
            .run(&xlsx(), MediaFormat::Xlsx)
            .is_err()
    );
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file("word/document.xml", SimpleFileOptions::default())
        .expect("start part");
    writer
        .write_all(&vec![b' '; 1024 * 1024])
        .expect("write part");
    let bomb = writer.finish().expect("finish zip").into_inner();
    let error = extract(&bomb, MediaFormat::Docx).expect_err("ratio limit");
    assert!(error.to_string().contains("limit"), "{error}");
}

/// A quote is counted exactly within the text its locator names, across
/// a line range's joined lines, and across the whole source when there is
/// no locator; text elsewhere, containers, and empty quotes count zero.
/// Occurrences that overlap are each counted.
///
/// # Panics
/// Panics when a count differs.
#[test]
fn quoted_counts_exact_occurrences_at_the_location() {
    let json = units(
        &ExtractOutput::Json {
            value: json!({"text": "Rain fell. Rain fell. It stopped.", "note": "It stopped."}),
        },
        b"",
    );
    let text = Locator::JsonPointer("/text".to_owned());
    assert_eq!(quoted(&json, Some(&text), "It stopped."), 1);
    assert_eq!(quoted(&json, Some(&text), "Rain fell."), 2);
    assert_eq!(quoted(&json, Some(&text), "it stopped."), 0, "exact case");
    assert_eq!(quoted(&json, Some(&text), ""), 0);
    assert_eq!(
        quoted(&json, Some(&Locator::JsonPointer(String::new())), "It"),
        0
    );
    assert_eq!(quoted(&json, None, "It stopped."), 2, "both leaves");
    let file = lines("alpha\nbeta gamma\ndelta");
    let range = |start, end| Locator::Lines { start, end };
    assert_eq!(quoted(&file, Some(&range(1, 2)), "alpha\nbeta"), 1);
    assert_eq!(quoted(&file, Some(&range(3, 3)), "beta"), 0);
    assert_eq!(quoted(&file, Some(&range(1, 3)), "ha\nbeta gamma\ndel"), 1);
    assert_eq!(quoted(&file, Some(&range(1, 3)), "ha\nbeta\ndel"), 0);
    assert_eq!(quoted(&lines("a\na\na"), Some(&range(1, 3)), "a\na"), 2);
    assert_eq!(quoted(&file, None, "gamma"), 1);
    assert_eq!(
        quoted(&file, None, "alpha\nbeta"),
        0,
        "units are searched apart"
    );
    let repeats = units(
        &ExtractOutput::Json {
            value: json!({"fruit": "banana", "accent": "ééé"}),
        },
        b"",
    );
    let fruit = Locator::JsonPointer("/fruit".to_owned());
    let accent = Locator::JsonPointer("/accent".to_owned());
    assert_eq!(
        quoted(&repeats, Some(&fruit), "ana"),
        2,
        "overlapping starts"
    );
    assert_eq!(quoted(&repeats, Some(&fruit), "ban"), 1);
    assert_eq!(quoted(&repeats, Some(&fruit), "Ana"), 0, "exact case");
    assert_eq!(quoted(&repeats, Some(&accent), "éé"), 2, "character starts");
    assert_eq!(quoted(&repeats, Some(&accent), "e"), 0, "no normalization");
}

/// Every supported format's output survives the Citation Index's persisted
/// JSON form exactly, and the reloaded output locates and quotes the same
/// original coordinates: PDF pages, PPTX slides, DOCX paragraph and table
/// pointers, XLSX sheet and cell pointers, JSON scalar and container
/// pointers, and inclusive text line ranges.
///
/// # Panics
/// Panics when a reloaded output or one of its units differs.
#[test]
fn outputs_round_trip_through_their_persisted_form() {
    let text = b"first line\nsecond line\n";
    let json = br#"{"plan":{"tiers":[{"days":30}]},"active":true}"#;
    let cases: [(Vec<u8>, MediaFormat, Locator, &str); 9] = [
        (
            pdf(&["Refunds within 30 days", "Page two"]),
            MediaFormat::Pdf,
            Locator::Page(2),
            "two",
        ),
        (pptx(), MediaFormat::Pptx, Locator::Slide(1), "Say 30 days"),
        (
            docx(),
            MediaFormat::Docx,
            Locator::JsonPointer("/blocks/1/rows/1/1".to_owned()),
            "EU",
        ),
        (
            xlsx(),
            MediaFormat::Xlsx,
            Locator::JsonPointer("/sheets/0/cells/1/value".to_owned()),
            "30",
        ),
        (
            json.to_vec(),
            MediaFormat::Json,
            Locator::JsonPointer("/plan/tiers/0/days".to_owned()),
            "30",
        ),
        (
            b"a,b\n1,\"x,y\"\n".to_vec(),
            MediaFormat::Csv,
            Locator::Lines { start: 2, end: 2 },
            "x,y",
        ),
        (
            text.to_vec(),
            MediaFormat::Text,
            Locator::Lines { start: 1, end: 2 },
            "second",
        ),
        (
            b"# Title\nbody".to_vec(),
            MediaFormat::Markdown,
            Locator::Lines { start: 1, end: 1 },
            "Title",
        ),
        (
            b"<p>x</p>".to_vec(),
            MediaFormat::Html,
            Locator::Lines { start: 1, end: 1 },
            "<p>x</p>",
        ),
    ];
    for (bytes, format, locator, quote) in cases {
        let ledger = wyrd_runtime::resources::ByteLedger::new(u64::MAX);
        let mut memory = ledger.empty_charge();
        let output = Extraction::charged(&ExtractLimits::default(), &mut memory)
            .run_charged(&bytes, format)
            .expect("capacity")
            .expect("extracts");
        let stored = serde_json::to_vec(&output).expect("serializes");
        let mut charge = wyrd_runtime::resources::ByteLedger::new(u64::MAX).empty_charge();
        let reloaded = crate::reload(&stored, format, &mut charge)
            .expect("memory")
            .expect("reloads");
        assert_eq!(reloaded, output, "{format}");
        let located = units(&reloaded, &bytes);
        assert_eq!(located, units(&output, &bytes), "{format}");
        let (value, held) = crate::action_value(output, memory).expect("action fits");
        assert_eq!(
            serde_json::to_vec(&value).expect("action JSON"),
            stored,
            "{format}"
        );
        assert!(held.bytes() > 0);
        drop((value, held));
        assert_eq!(ledger.used(), 0);
        assert!(locates(&located, &locator), "{format}: {locator:?}");
        assert_eq!(
            quoted(&located, Some(&locator), quote),
            1,
            "{format}: {quote}"
        );
    }
    let json_units = units(&extract(json, MediaFormat::Json).expect("json"), json);
    for container in ["", "/plan", "/plan/tiers", "/plan/tiers/0"] {
        assert!(
            locates(&json_units, &Locator::JsonPointer(container.to_owned())),
            "{container:?}"
        );
    }
    let docx_units = units(&extract(&docx(), MediaFormat::Docx).expect("docx"), b"");
    assert!(locates(
        &docx_units,
        &Locator::JsonPointer("/blocks/0/text".to_owned())
    ));
    assert!(!locates(&docx_units, &Locator::Lines { start: 1, end: 1 }));
    let text_units = units(&extract(text, MediaFormat::Text).expect("text"), text);
    assert!(!locates(&text_units, &Locator::Lines { start: 2, end: 3 }));
}

/// A malformed index falls through to extraction without retaining a
/// partial output. A valid object from another profile also cannot be used.
///
/// # Panics
/// Panics if a record with the wrong tag, fields or shape is accepted or
/// rejected as a capacity problem despite ample memory.
#[test]
fn reload_rejects_malformed_records() {
    let ledger = wyrd_runtime::resources::ByteLedger::new(4096);
    for (format, invalid) in [
        (MediaFormat::Csv, r#"["csv",[["x"]]]"#),
        (MediaFormat::Csv, r#"{"format":"text","rows":[["x"]]}"#),
        (MediaFormat::Csv, r#"{"format":"csv","rows":["x"]}"#),
        (MediaFormat::Csv, r#"{"format":"csv","rows":[["x"],[1]]}"#),
        (
            MediaFormat::Csv,
            r#"{"format":"csv","rows":[["x"]],"extra":0}"#,
        ),
        (
            MediaFormat::Docx,
            r#"{"format":"docx","blocks":[{"kind":"paragraph","text":"x"}]}"#,
        ),
        (
            MediaFormat::Docx,
            r#"{"format":"docx","blocks":[{"kind":"table","rows":[],"rows":[]}]}"#,
        ),
        (
            MediaFormat::Pptx,
            r#"{"format":"pptx","slides":[[1,null,[],[],""]]}"#,
        ),
        (
            MediaFormat::Xlsx,
            r#"{"format":"xlsx","sheets":[{"name":"S","cells":[{"address":"A1","value":[],"formula":null,"error":null}]}]}"#,
        ),
        (MediaFormat::Pdf, r#"{"format":"text","text":"x"}"#),
    ] {
        let mut charge = ledger.empty_charge();
        let decoded = crate::reload(invalid.as_bytes(), format, &mut charge)
            .expect("enough memory to validate a small record");
        assert!(decoded.is_err(), "{invalid}");
        assert_eq!(charge.bytes(), 0, "{invalid}");
    }
}

/// Many short object keys still need ordered entries, lookup buckets and
/// nested strings. Reload must retain precisely the same document charge.
///
/// # Panics
/// Panics if object growth bypasses admission, loses ordering or leaks memory.
#[test]
fn ordered_json_objects_keep_their_charge_across_reload() {
    use wyrd_runtime::resources::ByteLedger;

    let source = format!(
        "{{{}}}",
        (0..256)
            .rev()
            .map(|key| format!(r#""{key}":{{"label":"item-{key}"}}"#))
            .collect::<Vec<_>>()
            .join(",")
    );
    let limits = ExtractLimits::default();
    let ledger = ByteLedger::new(1 << 20);
    let mut memory = ledger.empty_charge();
    let pressure = ledger.try_charge((1 << 20) - 16_384).expect("leave 16 KiB");
    assert!(
        Extraction::charged(&limits, &mut memory)
            .run_charged(source.as_bytes(), MediaFormat::Json)
            .is_err()
    );
    assert_eq!(memory.bytes(), 0);
    drop(pressure);
    let output = Extraction::charged(&limits, &mut memory)
        .run_charged(source.as_bytes(), MediaFormat::Json)
        .expect("capacity")
        .expect("valid document");
    let stored = serde_json::to_vec(&output).expect("canonical output");
    let mut reloaded = memory.sibling();
    let restored = crate::reload(&stored, MediaFormat::Json, &mut reloaded)
        .expect("capacity")
        .expect("reload");
    assert_eq!(memory.bytes(), reloaded.bytes());
    let ExtractOutput::Json { value } = restored else {
        panic!("expected JSON")
    };
    assert_eq!(serde_json::to_string(&value).expect("JSON"), source);
}

/// Word paragraphs and overlapping slide and notes parts require temporary
/// memory beyond the final output. Refusal must preserve the caller's
/// source, and a retry must release all temporary storage before returning.
///
/// # Panics
/// Panics if a supported part bypasses admission or retains its working memory.
#[test]
fn office_xml_charges_live_parts_and_releases_them_on_retry() {
    let paragraphs = "<p><r><t>x</t></r></p>".repeat(1024);
    let word = ooxml(&[(
        "word/document.xml",
        &format!("<document><body>{paragraphs}</body></document>"),
    )]);
    let deck = ooxml(&[
        (
            "ppt/presentation.xml",
            r#"<presentation><sldId id="slide"/></presentation>"#,
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            r#"<Relationships><Relationship Id="slide" Target="slides/slide.xml"/></Relationships>"#,
        ),
        (
            "ppt/slides/slide.xml",
            &format!("<sld><sp>{paragraphs}</sp></sld>"),
        ),
        (
            "ppt/slides/_rels/slide.xml.rels",
            r#"<Relationships><Relationship Id="notes" Target="../notesSlides/notesSlide.xml"/></Relationships>"#,
        ),
        (
            "ppt/notesSlides/notesSlide.xml",
            &format!("<notes><sp><ph/>{paragraphs}</sp></notes>"),
        ),
    ]);
    for (format, source, room) in [
        (MediaFormat::Docx, word, 128 << 10),
        (MediaFormat::Pptx, deck, 512 << 10),
    ] {
        let limits = ExtractLimits::default();
        let ledger = wyrd_runtime::resources::ByteLedger::new(4 << 20);
        let mut memory = ledger.try_charge(source.len() as u64).expect("source fits");
        let pressure = ledger
            .try_charge(ledger.available() - room)
            .expect("pressure");
        let before = ledger.used();
        assert!(
            Extraction::charged(&limits, &mut memory)
                .run_charged(&source, format)
                .is_err(),
            "{format} must admit its temporary XML parts"
        );
        assert_eq!(ledger.used(), before);
        drop(pressure);
        let output = Extraction::charged(&limits, &mut memory)
            .run_charged(&source, format)
            .expect("pressure released")
            .expect("valid Office document");
        match &output {
            ExtractOutput::Docx { blocks } => assert_eq!(blocks.len(), 1024),
            ExtractOutput::Pptx { slides } => {
                assert_eq!(slides[0].paragraphs.len(), 1024);
                assert_eq!(slides[0].notes.lines().count(), 1024);
            }
            _ => panic!("expected a Word document or presentation"),
        }
        assert_eq!(ledger.used(), memory.bytes());
        assert!(memory.bytes() - (source.len() as u64) < 128 << 10);
        drop((output, memory));
        assert_eq!(ledger.used(), 0);
    }
}
