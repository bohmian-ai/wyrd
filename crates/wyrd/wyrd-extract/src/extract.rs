//! The one format extraction path behind `extract` actions, `fs.extract`,
//! workspace evidence views, and citation validation.
//!
//! [`Extraction::run`] turns pinned original bytes into the locked
//! [`ExtractOutput`] shape. PDF text comes from `lopdf`, XLSX cells from
//! `calamine`, and DOCX/PPTX structure from their OOXML parts read with
//! `zip` and `quick-xml`. Every OOXML container first passes [`zip_guard`],
//! which streams each entry under the archive byte, entry, and ratio limits
//! so no parser sees an archive bomb. [`crate::Units`] projects an output into the
//! located text units citation validation checks, and [`crate::lines`] numbers the
//! actual lines `fs.read` and `fs.search` serve. Extraction is text and
//! structure only.

use std::io::{Cursor, Read, Seek, SeekFrom};

use calamine::{Data, Reader as _, Xlsx};
use quick_xml::events::Event;
use serde_json::Number;
use wyrd_runtime::resources::{ByteCharge, LedgerRefusal};
use wyrd_spec::MediaFormat;
use wyrd_spec::card::verifier::extract::{
    CellValue, DocxBlock, ExtractOutput, PdfPage, PptxSlide, Table, XlsxCell, XlsxSheet,
};
use wyrd_spec::verification::execution::{Citation, Locator};
use zip::ZipArchive;

/// The extractor identity recorded as `extract` provenance.
pub const EXTRACT_VERSION: &str = "wyrd-extract/1";

/// The archive and extraction limits one [`Extraction`] enforces.
///
/// The hosted server projects its configured Deployment limits into this shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExtractLimits {
    /// Largest decompressed bytes per archive, including OOXML containers.
    pub archive_max_bytes: u64,
    /// Most entries per archive.
    pub archive_max_entries: usize,
    /// Largest decompressed/compressed ratio per archive.
    pub archive_max_ratio: u64,
    /// Most PDF pages or PPTX slides per extraction.
    pub extract_max_pages: usize,
    /// Most extracted text bytes per extraction.
    pub extract_text_max_bytes: usize,
}

impl Default for ExtractLimits {
    /// The approved Deployment limit defaults.
    fn default() -> Self {
        Self {
            archive_max_bytes: 200 * 1024 * 1024,
            archive_max_entries: 10_000,
            archive_max_ratio: 100,
            extract_max_pages: 500,
            extract_text_max_bytes: 10 * 1024 * 1024,
        }
    }
}

/// A document the extractor refuses: a non-extractable format, bytes that do
/// not parse as the declared format, or a limit breach.
///
/// Every refusal is final for these bytes; retrying cannot succeed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ExtractError(
    /// Why the bytes were refused, naming the format or limit; the error
    /// displays exactly this text.
    pub String,
);

/// Word's table column limit; a DOCX row spanning more is malformed.
const DOCX_MAX_COLUMNS: usize = 63;

/// One extraction under the Deployment limits.
///
/// Enforces the text limit separately from output capacity. The memory
/// parameter keeps the standalone `run` interface unavailable on charged
/// extractions, whose callers must handle retryable ledger pressure.
pub struct Extraction<'a, M = ()> {
    /// Hosted runs borrow the charge that stays with the resulting output.
    memory: M,
    /// The limits in force.
    limits: &'a ExtractLimits,
    /// Extracted text bytes so far.
    text_bytes: usize,
}

impl<'a> Extraction<'a> {
    /// A standalone extraction outside the hosted process budget.
    #[must_use]
    pub const fn new(limits: &'a ExtractLimits) -> Self {
        Self {
            limits,
            memory: (),
            text_bytes: 0,
        }
    }

    /// Extract `bytes` of `format` into the locked output shape.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a non-extractable format, a file
    /// that does not parse as `format`, an encrypted PDF, a document above
    /// the page or text limit, or an OOXML container failing [`zip_guard`].
    ///
    /// # Panics
    /// A standalone run has no ledger and cannot receive a ledger refusal.
    pub fn run(self, bytes: &[u8], format: MediaFormat) -> Result<ExtractOutput, ExtractError> {
        Extraction {
            memory: None,
            limits: self.limits,
            text_bytes: 0,
        }
        .run_charged(bytes, format)
        .expect("a standalone extraction has no ledger")
    }

    /// Admit output capacity before reserving it. Keep this charge through
    /// the last consumer. Office XML working charges drop with their parts.
    #[must_use]
    pub const fn charged(
        limits: &'a ExtractLimits,
        memory: &'a mut ByteCharge,
    ) -> Extraction<'a, Option<&'a mut ByteCharge>> {
        Extraction {
            limits,
            memory: Some(memory),
            text_bytes: 0,
        }
    }
}

/// A parser refusal is permanent for these bytes. Ledger pressure is retryable.
#[derive(Debug, thiserror::Error)]
enum BuildError {
    /// The document cannot be extracted under the configured limits.
    #[error(transparent)]
    Document(#[from] ExtractError),
    /// The next allocation cannot fit in the shared process budget.
    #[error(transparent)]
    Busy(#[from] LedgerRefusal),
}

impl Extraction<'_, Option<&mut ByteCharge>> {
    /// Build a canonical document without reserving unused extraction limits.
    /// A failed build returns only the capacity it added to the caller's charge.
    ///
    /// # Errors
    /// The outer error is a retryable ledger refusal. The inner error is a
    /// document that fails parsing or violates the extraction limits.
    pub fn run_charged(
        mut self,
        bytes: &[u8],
        format: MediaFormat,
    ) -> Result<Result<ExtractOutput, ExtractError>, LedgerRefusal> {
        let before = self.memory.as_deref().map_or(0, ByteCharge::bytes);
        let result = self.build(bytes, format);
        if result.is_err()
            && let Some(memory) = self.memory
        {
            memory.shrink(memory.bytes() - before);
        }
        match result {
            Ok(output) => Ok(Ok(output)),
            Err(BuildError::Document(error)) => Ok(Err(error)),
            Err(BuildError::Busy(error)) => Err(error),
        }
    }

    /// Start the output charge before any format-specific allocation.
    ///
    /// # Errors
    /// Propagates document refusals and insufficient memory separately.
    fn build(&mut self, bytes: &[u8], format: MediaFormat) -> Result<ExtractOutput, BuildError> {
        self.admit(size_of::<ExtractOutput>())?;
        match format {
            MediaFormat::Pdf => self.pdf(bytes),
            MediaFormat::Pptx => self.pptx(bytes),
            MediaFormat::Docx => self.docx(bytes),
            MediaFormat::Xlsx => self.xlsx(bytes),
            MediaFormat::Csv => {
                let mut rows = Vec::new();
                let mut reader = csv::ReaderBuilder::new()
                    .has_headers(false)
                    .flexible(true)
                    .from_reader(bytes);
                for record in reader.records() {
                    let record = record.map_err(|error| refused(format, &error))?;
                    let mut row = self.list(record.len())?;
                    for cell in &record {
                        row.push(self.text(cell)?);
                    }
                    self.push(&mut rows, row)?;
                }
                Ok(ExtractOutput::Csv { rows })
            }
            MediaFormat::Json => {
                self.charge(bytes.len())?;
                let value = match self.memory.as_deref_mut() {
                    Some(memory) => crate::json::decode(bytes, memory)?,
                    None => serde_json::from_slice(bytes),
                }
                .map_err(|error| refused(format, &error))?;
                Ok(ExtractOutput::Json { value })
            }
            MediaFormat::Text => Ok(ExtractOutput::Text {
                text: self.utf8(bytes, format)?,
            }),
            MediaFormat::Markdown => Ok(ExtractOutput::Markdown {
                text: self.utf8(bytes, format)?,
            }),
            MediaFormat::Html => Ok(ExtractOutput::Html {
                text: self.utf8(bytes, format)?,
            }),
            MediaFormat::Doc | MediaFormat::Xls | MediaFormat::Ppt => Err(terminal(format!(
                "{format} is a legacy Office format; convert it to {}x before extracting",
                format.as_str()
            ))
            .into()),
            other => Err(terminal(format!(
                "{other} has no text extraction; bind images to a native media placeholder \
                 and archives to a workspace path"
            ))
            .into()),
        }
    }

    /// Charge `len` extracted text bytes.
    ///
    /// # Errors
    /// Returns [`ExtractError`] once the text limit is exceeded.
    fn charge(&mut self, len: usize) -> Result<(), ExtractError> {
        self.text_bytes = self.text_bytes.saturating_add(len);
        if self.text_bytes > self.limits.extract_text_max_bytes {
            return Err(terminal(format!(
                "extracted text exceeds the {}-byte limit",
                self.limits.extract_text_max_bytes
            )));
        }
        Ok(())
    }

    /// Admit a single allocation before the caller performs it.
    ///
    /// # Errors
    /// Returns the ledger refusal if the process cannot hold the allocation.
    fn admit(&mut self, bytes: usize) -> Result<(), LedgerRefusal> {
        if bytes > 0
            && let Some(memory) = &mut self.memory
        {
            memory.try_grow(bytes as u64)?;
        }
        Ok(())
    }

    /// Reserve exactly the known count of output elements.
    ///
    /// # Errors
    /// Returns a refusal before allocating if the capacity does not fit.
    fn list<T>(&mut self, count: usize) -> Result<Vec<T>, LedgerRefusal> {
        self.admit(count.saturating_mul(size_of::<T>()))?;
        Ok(Vec::with_capacity(count))
    }

    /// Grow a list of unknown length geometrically, admitting each capacity
    /// increase explicitly so `push` itself cannot trigger an allocation.
    ///
    /// # Errors
    /// Returns a refusal before growing the list if the increase does not fit.
    fn push<T>(&mut self, items: &mut Vec<T>, item: T) -> Result<(), LedgerRefusal> {
        if items.len() == items.capacity() {
            let extra = items.len().max(1);
            self.admit(extra.saturating_mul(size_of::<T>()))?;
            items.reserve_exact(extra);
        }
        items.push(item);
        Ok(())
    }

    /// Copy an output field after admitting its UTF-8 bytes. Metadata such as
    /// paragraph styles and cell addresses consumes memory but no text quota.
    ///
    /// # Errors
    /// Returns a refusal when the field does not fit.
    fn copy(&mut self, value: &str) -> Result<String, LedgerRefusal> {
        self.admit(value.len())?;
        Ok(value.to_owned())
    }

    /// Check the configured limit and available memory before copying text.
    ///
    /// # Errors
    /// Returns a text-limit or ledger refusal.
    fn text(&mut self, text: &str) -> Result<String, BuildError> {
        self.charge(text.len())?;
        Ok(self.copy(text)?)
    }

    /// Charge and decode UTF-8 source text.
    ///
    /// # Errors
    /// Returns a refusal for invalid UTF-8, text above the limit or low memory.
    fn utf8(&mut self, bytes: &[u8], format: MediaFormat) -> Result<String, BuildError> {
        let text = std::str::from_utf8(bytes).map_err(|error| refused(format, &error))?;
        self.text(text)
    }

    /// Refuse a document with more than the page limit.
    ///
    /// # Errors
    /// Returns [`ExtractError`] above [`ExtractLimits::extract_max_pages`].
    fn pages(&self, count: usize, what: &str) -> Result<(), ExtractError> {
        if count > self.limits.extract_max_pages {
            return Err(terminal(format!(
                "the document has {count} {what}, above the {}-{what} extraction limit",
                self.limits.extract_max_pages
            )));
        }
        Ok(())
    }

    /// PDF text by page, each page's decoded content bounded by the text
    /// limit.
    ///
    /// # Errors
    /// Returns a document refusal for malformed, encrypted or over-limit PDFs,
    /// or a ledger refusal before growing the output.
    fn pdf(&mut self, bytes: &[u8]) -> Result<ExtractOutput, BuildError> {
        let document =
            lopdf::Document::load_mem(bytes).map_err(|error| refused(MediaFormat::Pdf, &error))?;
        if document.is_encrypted() {
            return Err(terminal("encrypted PDFs cannot be extracted".to_owned()).into());
        }
        let numbers = document.get_pages();
        self.pages(numbers.len(), "pages")?;
        let mut pages = self.list(numbers.len())?;
        for number in numbers.into_keys() {
            let text = document
                .extract_text_with_limit(&[number], self.limits.extract_text_max_bytes)
                .map_err(|error| refused(MediaFormat::Pdf, &error))?;
            pages.push(PdfPage {
                number,
                text: self.text(text.trim_end())?,
            });
        }
        Ok(ExtractOutput::Pdf { pages })
    }

    /// Append one paragraph after admitting its text and any separator.
    ///
    /// # Errors
    /// Returns a text-limit or ledger refusal.
    fn append_paragraph(
        &mut self,
        text: &mut String,
        node: &Node,
        separator: bool,
    ) -> Result<(), BuildError> {
        let mut len = usize::from(separator);
        node.runs(&mut |run| len += run.len());
        self.charge(len)?;
        let needed = text.len() + len;
        if needed > text.capacity() {
            let capacity = needed.max(text.capacity().saturating_mul(2));
            self.admit(capacity - text.capacity())?;
            text.reserve_exact(capacity - text.len());
        }
        if separator {
            text.push('\n');
        }
        node.runs(&mut |run| text.push_str(run));
        Ok(())
    }

    /// Extract one paragraph or all paragraphs under a shape or table cell.
    /// Only titles omit empty paragraphs.
    ///
    /// # Errors
    /// Returns a text-limit or ledger refusal.
    fn paragraphs(&mut self, node: &Node, title: bool) -> Result<String, BuildError> {
        let mut text = String::new();
        if node.name == "p" {
            self.append_paragraph(&mut text, node, false)?;
        } else {
            let mut separator = false;
            node.visit("p", &mut |p| {
                if !title || p.has_text() {
                    self.append_paragraph(&mut text, p, separator)?;
                    separator = true;
                }
                Ok(())
            })?;
        }
        Ok(text)
    }

    /// PPTX slides in presentation order with title, body paragraphs, tables,
    /// and speaker notes.
    ///
    /// # Errors
    /// Returns a document refusal for an unsafe container, malformed parts or
    /// breached limits, or a ledger refusal before growing the output.
    fn pptx(&mut self, bytes: &[u8]) -> Result<ExtractOutput, BuildError> {
        let mut parts = Parts::open(bytes, MediaFormat::Pptx, self)?;
        let presentation = parts.xml("ppt/presentation.xml")?;
        let rels = parts.rels("ppt/presentation.xml")?;
        let mut count = 0;
        presentation.value.visit("sldId", &mut |_| {
            count += 1;
            self.pages(count, "slides")?;
            Ok(())
        })?;
        let mut slides = self.list(count)?;
        presentation.value.visit("sldId", &mut |id| {
            // `sldId` carries both a numeric `id` and the relationship `r:id`.
            let path = id
                .attrs
                .iter()
                .filter(|(key, _)| key == "id")
                .find_map(|(_, rel)| {
                    let pos = rels.value.binary_search_by(|(id, _)| id.cmp(rel)).ok()?;
                    Some(&rels.value[pos].1)
                })
                .ok_or_else(|| refused(MediaFormat::Pptx, &"a slide has no part"))?;
            let slide = parts.xml(path)?;
            let mut notes = String::new();
            if let Some((_, target)) = parts
                .rels(path)?
                .value
                .iter()
                .find(|(_, target)| target.contains("notesSlide"))
            {
                let mut separator = false;
                parts.xml(target)?.value.visit("sp", &mut |shape| {
                    if placeholder(shape) == Some("body") {
                        shape.visit("p", &mut |p| {
                            self.append_paragraph(&mut notes, p, separator)?;
                            separator = true;
                            Ok(())
                        })?;
                    }
                    Ok(())
                })?;
            }
            let mut title: Option<String> = None;
            let mut paragraphs = Vec::new();
            slide.value.visit("sp", &mut |shape| {
                if matches!(placeholder(shape), Some("title" | "ctrTitle")) {
                    if let Some(previous) = title.take() {
                        let released = previous.capacity();
                        drop(previous);
                        if let Some(memory) = &mut self.memory {
                            memory.shrink(released as u64);
                        }
                    }
                    title = Some(self.paragraphs(shape, true)?);
                } else {
                    shape.visit("p", &mut |node| {
                        let text = self.paragraphs(node, false)?;
                        if !text.is_empty() {
                            self.push(&mut paragraphs, text)?;
                        }
                        Ok(())
                    })?;
                }
                Ok(())
            })?;
            let mut tables = Vec::new();
            slide.value.visit("tbl", &mut |table| {
                let mut rows = Vec::new();
                for row in table.children("tr") {
                    let mut cells = Vec::new();
                    for cell in row.children("tc") {
                        let covered =
                            cell.attr("hMerge") == Some("1") || cell.attr("vMerge") == Some("1");
                        let text = if covered {
                            String::new()
                        } else {
                            self.paragraphs(cell, false)?
                        };
                        self.push(&mut cells, text)?;
                    }
                    self.push(&mut rows, cells)?;
                }
                self.push(&mut tables, Table { rows })?;
                Ok(())
            })?;
            slides.push(PptxSlide {
                number: u32::try_from(slides.len() + 1).unwrap_or(u32::MAX),
                title,
                paragraphs,
                tables,
                notes,
            });
            Ok(())
        })?;
        Ok(ExtractOutput::Pptx { slides })
    }

    /// DOCX paragraphs and tables in body order.
    ///
    /// # Errors
    /// Returns a refusal for an unsafe container, missing or malformed
    /// document parts, or exhausted text or memory budgets.
    fn docx(&mut self, bytes: &[u8]) -> Result<ExtractOutput, BuildError> {
        let document = Parts::open(bytes, MediaFormat::Docx, self)?.xml("word/document.xml")?;
        let body = document
            .value
            .descendant("body")
            .ok_or_else(|| refused(MediaFormat::Docx, &"the document has no body"))?;
        let mut blocks = Vec::new();
        self.docx_blocks(body, &mut blocks)?;
        Ok(ExtractOutput::Docx { blocks })
    }

    /// Append the paragraphs and tables under `parent`, descending into
    /// content controls.
    ///
    /// A merged cell's `gridSpan` expands into covered blank cells, so each
    /// row is checked against Word's column limit before expanding.
    ///
    /// # Errors
    /// Returns a refusal if text or memory is exhausted, or if row spans
    /// are invalid or exceed [`DOCX_MAX_COLUMNS`].
    fn docx_blocks(
        &mut self,
        parent: &Node,
        blocks: &mut Vec<DocxBlock>,
    ) -> Result<(), BuildError> {
        for node in parent.nodes() {
            match node.name.as_str() {
                "p" => {
                    let text = self.paragraphs(node, false)?;
                    let style = node
                        .child("pPr")
                        .and_then(|properties| properties.child("pStyle"))
                        .and_then(|style| style.attr("val"))
                        .map(|style| self.copy(style))
                        .transpose()?;
                    self.push(blocks, DocxBlock::Paragraph { text, style })?;
                }
                "tbl" => {
                    let mut rows = Vec::new();
                    for row in node.children("tr") {
                        let mut cells = Vec::new();
                        for cell in row.children("tc") {
                            let properties = cell.child("tcPr");
                            let covered = properties
                                .and_then(|properties| properties.child("vMerge"))
                                .is_some_and(|merge| {
                                    merge.attr("val").is_none_or(|val| val == "continue")
                                });
                            let span = properties
                                .and_then(|properties| properties.child("gridSpan"))
                                .and_then(|span| span.attr("val"))
                                .map_or(Some(1), |val| val.parse::<usize>().ok())
                                .filter(|&span| span >= 1 && cells.len() + span <= DOCX_MAX_COLUMNS)
                                .ok_or_else(|| {
                                    refused(
                                        MediaFormat::Docx,
                                        &format!(
                                            "a table row spans more than {DOCX_MAX_COLUMNS} columns"
                                        ),
                                    )
                                })?;
                            let text = if covered {
                                String::new()
                            } else {
                                self.paragraphs(cell, false)?
                            };
                            self.push(&mut cells, text)?;
                            for _ in 1..span {
                                self.push(&mut cells, String::new())?;
                            }
                        }
                        self.push(&mut rows, cells)?;
                    }
                    self.push(blocks, DocxBlock::Table { rows })?;
                }
                "sdt" => {
                    if let Some(content) = node.child("sdtContent") {
                        self.docx_blocks(content, blocks)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// XLSX cells by sheet in workbook order, row then column, with cached
    /// values, formulas, and errors.
    ///
    /// # Errors
    /// Returns a refusal for an unsafe or unreadable workbook, or when
    /// the text limit or memory budget is exhausted.
    fn xlsx(&mut self, bytes: &[u8]) -> Result<ExtractOutput, BuildError> {
        zip_guard(Cursor::new(bytes), self.limits)?;
        let mut workbook =
            Xlsx::new(Cursor::new(bytes)).map_err(|error| refused(MediaFormat::Xlsx, &error))?;
        let mut sheets = Vec::new();
        for name in workbook.sheet_names() {
            let values = workbook
                .worksheet_range(&name)
                .map_err(|error| refused(MediaFormat::Xlsx, &error))?;
            let formulas = workbook
                .worksheet_formula(&name)
                .map_err(|error| refused(MediaFormat::Xlsx, &error))?;
            // Both ranges yield used cells in row-major order. Merge them
            // directly instead of holding a second map of the whole sheet.
            let (row0, col0) = values.start().unwrap_or_default();
            let mut values = values
                .used_cells()
                .map(|(row, col, value)| (absolute(row0, col0, row, col), value))
                .peekable();
            let (row0, col0) = formulas.start().unwrap_or_default();
            let mut formulas = formulas
                .used_cells()
                .map(|(row, col, value)| (absolute(row0, col0, row, col), value))
                .peekable();
            let mut cells = Vec::new();
            while let Some(position) = values
                .peek()
                .map(|entry| entry.0)
                .into_iter()
                .chain(formulas.peek().map(|entry| entry.0))
                .min()
            {
                let (row, col) = position;
                let value = values
                    .next_if(|entry| entry.0 == position)
                    .map(|entry| entry.1);
                let (value, error) = match value {
                    Some(Data::Error(error)) => (None, Some(self.text(&error.to_string())?)),
                    Some(data) => (self.cell(data)?, None),
                    None => (None, None),
                };
                let formula =
                    if let Some((_, formula)) = formulas.next_if(|entry| entry.0 == position) {
                        let body = formula.trim_start_matches('=');
                        let len = body.len() + 1;
                        self.charge(len)?;
                        self.admit(len)?;
                        let mut text = String::with_capacity(len);
                        text.push('=');
                        text.push_str(body);
                        Some(text)
                    } else {
                        None
                    };
                let address = self.address(row, col)?;
                self.push(
                    &mut cells,
                    XlsxCell {
                        address,
                        value,
                        formula,
                        error,
                    },
                )?;
            }
            let name = self.text(&name)?;
            self.push(&mut sheets, XlsxSheet { name, cells })?;
        }
        Ok(ExtractOutput::Xlsx { sheets })
    }

    /// Render a zero-based worksheet location as a single admitted A1 string.
    /// A one-based u32 coordinate needs at most seven letters and ten digits.
    ///
    /// # Errors
    /// Returns a refusal if the address does not fit the ledger.
    ///
    /// # Panics
    /// The address is constructed exclusively from ASCII letters and digits.
    fn address(&mut self, row: u32, col: u32) -> Result<String, LedgerRefusal> {
        let mut address = [0; 17];
        let mut start = address.len();
        let mut row = u64::from(row) + 1;
        while row > 0 {
            start -= 1;
            address[start] = b'0' + u8::try_from(row % 10).expect("a decimal digit");
            row /= 10;
        }
        let mut col = u64::from(col) + 1;
        while col > 0 {
            start -= 1;
            address[start] = b'A' + u8::try_from((col - 1) % 26).expect("an alphabet index");
            col = (col - 1) / 26;
        }
        self.copy(std::str::from_utf8(&address[start..]).expect("ASCII cell address"))
    }

    /// The JSON value of one non-error cell; dates stay serial numbers and
    /// integral numbers serialize as integers.
    ///
    /// # Errors
    /// Returns a refusal if cell text exceeds the text or memory limit.
    fn cell(&mut self, data: &Data) -> Result<Option<CellValue>, BuildError> {
        // Rust prints integral floats without a fraction, so `30.0` parses back
        // as the integer `30` and compares equal to an authored `30`.
        let number = |value: f64| value.to_string().parse().ok().map(CellValue::Number);
        Ok(match data {
            Data::Int(value) => Some(CellValue::Number(Number::from(*value))),
            Data::Float(value) => number(*value),
            Data::DateTime(value) => number(value.as_f64()),
            Data::Bool(value) => Some(CellValue::Boolean(*value)),
            Data::String(value) | Data::DateTimeIso(value) | Data::DurationIso(value) => {
                Some(CellValue::String(self.text(value)?))
            }
            Data::Error(_) | Data::Empty => None,
        })
    }
}

/// Refuse an archive above the entry, decompressed-byte, or ratio limit.
///
/// Every entry is streamed through a reader capped at the remaining budget,
/// so a header that understates an entry's size cannot exceed it. The
/// archive is read from `source`, in memory or a file alike, so a staged
/// archive is guarded without loading it.
///
/// # Errors
/// Returns [`ExtractError`] for an unreadable archive or one over a
/// limit.
pub fn zip_guard(mut source: impl Read + Seek, limits: &ExtractLimits) -> Result<(), ExtractError> {
    let compressed = source
        .seek(SeekFrom::End(0))
        .map_err(|error| refused(MediaFormat::Zip, &error))?;
    let mut archive = ZipArchive::new(source).map_err(|error| refused(MediaFormat::Zip, &error))?;
    if archive.len() > limits.archive_max_entries {
        return Err(terminal(format!(
            "the archive has {} entries, above the {}-entry limit",
            archive.len(),
            limits.archive_max_entries
        )));
    }
    let budget = limits
        .archive_max_bytes
        .min(compressed.saturating_mul(limits.archive_max_ratio));
    let mut total = 0_u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| refused(MediaFormat::Zip, &error))?;
        total += std::io::copy(&mut entry.take(budget - total + 1), &mut std::io::sink())
            .map_err(|error| refused(MediaFormat::Zip, &error))?;
        if total > budget {
            return Err(terminal(format!(
                "the archive decompresses past its {budget}-byte limit"
            )));
        }
    }
    Ok(())
}

/// Whether `locator` names a location in `units`.
///
/// Pages and slides must be present; a line range must lie within the line
/// units; a JSON pointer must name a leaf (empty ones included) or a
/// container of leaves; a region
/// must sit on a present page.
#[must_use]
pub fn locates(units: &[(Locator, String)], locator: &Locator) -> bool {
    match locator {
        Locator::Page(_) | Locator::Slide(_) => units.iter().any(|(unit, _)| unit == locator),
        Locator::Region { page, .. } => units.iter().any(|(unit, _)| *unit == Locator::Page(*page)),
        Locator::Lines { start, end } => {
            *start >= 1
                && start <= end
                && units
                    .iter()
                    .any(|(unit, _)| *unit == Locator::Lines { start: *end, end: *end })
        }
        Locator::JsonPointer(pointer) => units.iter().any(|(unit, _)| {
            matches!(unit, Locator::JsonPointer(leaf)
                if leaf == pointer || leaf.strip_prefix(pointer.as_str()).is_some_and(|rest| rest.starts_with('/')))
        }),
    }
}

/// How many times `quote` occurs ([`Citation::occurrences`]) in the text `locator`
/// names in `units`: a page, slide, or JSON leaf's own text, or a line
/// range's lines joined by `\n`. Without a locator it is counted across
/// the source's leading kind of unit, each searched on its own, so a quote
/// never spans two units. A container pointer, a region, an absent location,
/// and an empty quote have no text to match and count zero.
///
/// The match is exact: no trimming, case folding, or normalization.
#[must_use]
pub fn quoted(units: &[(Locator, String)], locator: Option<&Locator>, quote: &str) -> usize {
    if quote.is_empty() {
        return 0;
    }
    let count = |text: &str| Citation::occurrences(text, quote);
    match locator {
        None => {
            let leading = units.first().map(|(unit, _)| std::mem::discriminant(unit));
            units
                .iter()
                .take_while(|(unit, _)| Some(std::mem::discriminant(unit)) == leading)
                .map(|(_, text)| count(text))
                .sum()
        }
        Some(Locator::Lines { start, end }) => {
            let within = |unit: &Locator| matches!(unit, Locator::Lines { start: at, .. } if start <= at && at <= end);
            let lines = units
                .iter()
                .filter(|(unit, _)| within(unit))
                .map(|(_, text)| text.as_str());
            let Some((first, rest)) = quote.split_once('\n') else {
                return lines.map(count).sum();
            };
            // A cross-line match must start at a suffix of the first line
            // and end at a prefix of the last. Never join the whole range.
            let mut remaining = lines;
            let mut matches = 0;
            while let Some(line) = remaining.next() {
                if line.ends_with(first) {
                    let mut next = remaining.clone();
                    let mut tail = rest;
                    while let Some((part, after)) = tail.split_once('\n') {
                        if next.next() != Some(part) {
                            break;
                        }
                        tail = after;
                    }
                    if !tail.contains('\n')
                        && next.next().is_some_and(|last| last.starts_with(tail))
                    {
                        matches += 1;
                    }
                }
            }
            matches
        }
        Some(Locator::Region { .. }) => 0,
        Some(locator) => units
            .iter()
            .find(|(unit, _)| unit == locator)
            .map_or(0, |(_, text)| count(text)),
    }
}

/// A parsed part or relationship index keeps its working charge until its
/// last use. Multiple live parts draw from the same ledger as the output.
struct Part<T> {
    /// Parsed data independent of the original XML bytes.
    value: T,
    /// Capacity owned by this part, absent for standalone extraction.
    _memory: Option<ByteCharge>,
}

/// The parts of one guarded OOXML container.
struct Parts<'a> {
    /// The container.
    archive: ZipArchive<Cursor<&'a [u8]>>,
    /// Format named in refusals.
    format: MediaFormat,
    /// Same limits as the extraction that opened the archive.
    limits: &'a ExtractLimits,
    /// Source of independent working charges for each open part.
    memory: Option<ByteCharge>,
}

impl<'a> Parts<'a> {
    /// Open `bytes` as an OOXML container after [`zip_guard`].
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a container failing the guard.
    fn open(
        bytes: &'a [u8],
        format: MediaFormat,
        output: &Extraction<'a, Option<&mut ByteCharge>>,
    ) -> Result<Self, ExtractError> {
        zip_guard(Cursor::new(bytes), output.limits)
            .map_err(|error| terminal(format!("{format}: {error}")))?;
        let archive =
            ZipArchive::new(Cursor::new(bytes)).map_err(|error| refused(format, &error))?;
        Ok(Self {
            archive,
            format,
            limits: output.limits,
            memory: output.memory.as_deref().map(ByteCharge::sibling),
        })
    }

    /// Use the normal capacity admission helpers with an independent lifetime.
    ///
    /// # Errors
    /// Propagates a document refusal or temporary memory pressure.
    fn working<T>(
        &self,
        build: impl FnOnce(&mut Extraction<'_, Option<&mut ByteCharge>>) -> Result<T, BuildError>,
    ) -> Result<Part<T>, BuildError> {
        let mut memory = self.memory.as_ref().map(ByteCharge::sibling);
        let value = build(&mut Extraction {
            limits: self.limits,
            memory: memory.as_mut(),
            text_bytes: 0,
        })?;
        Ok(Part {
            value,
            _memory: memory,
        })
    }

    /// Read only the admitted part length and keep its charge through parsing.
    ///
    /// # Errors
    /// Returns a document refusal for a bad part or a ledger refusal before growth.
    fn xml(&mut self, name: &str) -> Result<Part<Node>, BuildError> {
        let format = self.format;
        let mut memory = self.memory.as_ref().map(ByteCharge::sibling);
        let mut part = self
            .archive
            .by_name(name)
            .map_err(|error| refused(format, &format!("{name}: {error}")))?;
        let size = part.size();
        if size > self.limits.archive_max_bytes {
            return Err(refused(format, &"the XML part exceeds the archive limit").into());
        }
        if let Some(held) = &mut memory {
            held.try_grow(size)?;
        }
        let mut bytes = vec![0; usize::try_from(size).map_err(|error| refused(format, &error))?];
        part.read_exact(&mut bytes)
            .map_err(|error| refused(format, &error))?;
        if part
            .read(&mut [0])
            .map_err(|error| refused(format, &error))?
            != 0
        {
            return Err(refused(format, &"the XML part exceeds its declared length").into());
        }
        drop(part);
        self.working(|work| Node::parse(&bytes, format, work))
    }

    /// Relationship targets sorted by ID for slide lookup and notes selection.
    ///
    /// # Errors
    /// Returns a document refusal for malformed relationships or a ledger refusal.
    fn rels(&mut self, name: &str) -> Result<Part<Vec<(String, String)>>, BuildError> {
        let (dir, file) = name.rsplit_once('/').unwrap_or(("", name));
        let mut memory = self.memory.as_ref().map(ByteCharge::sibling);
        if let Some(held) = &mut memory {
            held.try_grow((dir.len() + file.len() + "/_rels/.rels".len()) as u64)?;
        }
        let path = [dir, "/_rels/", file, ".rels"].concat();
        if self.archive.index_for_name(&path).is_none() {
            return Ok(Part {
                value: Vec::new(),
                _memory: None,
            });
        }
        let xml = self.xml(&path)?;
        self.working(|work| {
            let mut targets = Vec::new();
            for rel in xml.value.children("Relationship") {
                let (Some(id), Some(target)) = (rel.attr("Id"), rel.attr("Target")) else {
                    continue;
                };
                let resolved = if let Some(absolute) = target.strip_prefix('/') {
                    work.copy(absolute)?
                } else {
                    work.admit(dir.len() + 1 + target.len())?;
                    resolve(dir, target)
                };
                let id = work.copy(id)?;
                work.push(&mut targets, (id, resolved))?;
            }
            targets.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            Ok(targets)
        })
    }
}

/// Resolve `target` against the part directory in a single admitted buffer.
fn resolve(dir: &str, target: &str) -> String {
    let mut path = String::with_capacity(dir.len() + 1 + target.len());
    for segment in dir.split('/').chain(target.split('/')) {
        match segment {
            ".." => path.truncate(path.rfind('/').unwrap_or(0)),
            "." | "" => {}
            other => {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(other);
            }
        }
    }
    path
}

/// The placeholder type of a PPTX shape, `body` for an untyped placeholder.
fn placeholder(shape: &Node) -> Option<&str> {
    let ph = shape.descendant("ph")?;
    Some(ph.attr("type").unwrap_or("body"))
}

/// Absolute worksheet position of a range-relative cell.
fn absolute(row0: u32, col0: u32, row: usize, col: usize) -> (u32, u32) {
    (
        row0 + u32::try_from(row).unwrap_or(u32::MAX - row0),
        col0 + u32::try_from(col).unwrap_or(u32::MAX - col0),
    )
}

/// A terminal error with `reason`.
const fn terminal(reason: String) -> ExtractError {
    ExtractError(reason)
}

/// The refusal of a file that does not parse as `format`.
fn refused(format: MediaFormat, error: &dyn std::fmt::Display) -> ExtractError {
    terminal(format!("the file is not a readable {format}: {error}"))
}

/// One XML element with namespace prefixes dropped.
#[derive(Debug, Default)]
struct Node {
    /// Local element name.
    name: String,
    /// Attributes by local name.
    attrs: Vec<(String, String)>,
    /// Children in document order.
    children: Vec<Child>,
}

/// One element child.
#[derive(Debug)]
enum Child {
    /// A nested element.
    Node(Node),
    /// Character data with entities resolved.
    Text(String),
}

impl Node {
    /// Parse the root element, admitting the open stack and tree before growth.
    ///
    /// # Errors
    /// Returns a malformed document or a ledger refusal.
    fn parse(
        bytes: &[u8],
        format: MediaFormat,
        work: &mut Extraction<'_, Option<&mut ByteCharge>>,
    ) -> Result<Self, BuildError> {
        let mut reader = quick_xml::Reader::from_reader(bytes);
        let mut stack = Vec::new();
        work.push(&mut stack, Self::default())?;
        loop {
            let event = reader
                .read_event()
                .map_err(|error| refused(format, &error))?;
            let child = match event {
                Event::Start(start) => {
                    let node = Self::element(&start, work)?;
                    work.push(&mut stack, node)?;
                    continue;
                }
                Event::Empty(empty) => Child::Node(Self::element(&empty, work)?),
                Event::End(_) if stack.len() > 1 => {
                    Child::Node(stack.pop().expect("the open element is above the root"))
                }
                Event::Text(text) => Child::Text(
                    work.copy(&text.decode().map_err(|error| refused(format, &error))?)?,
                ),
                Event::CData(data) => Child::Text(
                    work.copy(&data.decode().map_err(|error| refused(format, &error))?)?,
                ),
                Event::GeneralRef(reference) => {
                    let mut buf = [0; 4];
                    let text = match reference.resolve_char_ref() {
                        Ok(Some(ch)) => ch.encode_utf8(&mut buf),
                        _ => quick_xml::escape::resolve_predefined_entity(
                            &reference
                                .decode()
                                .map_err(|error| refused(format, &error))?,
                        )
                        .unwrap_or_default(),
                    };
                    Child::Text(work.copy(text)?)
                }
                Event::Eof => break,
                _ => continue,
            };
            if let Some(parent) = stack.last_mut() {
                work.push(&mut parent.children, child)?;
            }
        }
        let stack_bytes = stack.capacity() * size_of::<Self>();
        let document = stack.into_iter().next().unwrap_or_default();
        if let Some(memory) = &mut work.memory {
            memory.shrink(stack_bytes as u64);
        }
        Ok(document
            .children
            .into_iter()
            .find_map(|child| match child {
                Child::Node(root) => Some(root),
                Child::Text(_) => None,
            })
            .unwrap_or_default())
    }

    /// Copy names and attributes from one XML tag.
    ///
    /// # Errors
    /// Returns a ledger refusal before growing the element.
    fn element(
        start: &quick_xml::events::BytesStart<'_>,
        work: &mut Extraction<'_, Option<&mut ByteCharge>>,
    ) -> Result<Self, LedgerRefusal> {
        let name = work.copy(&String::from_utf8_lossy(start.local_name().as_ref()))?;
        let mut attrs = Vec::new();
        for attr in start.attributes().flatten() {
            let key = work.copy(&String::from_utf8_lossy(attr.key.local_name().as_ref()))?;
            // XML normalization contracts entity references and line endings.
            // The raw span covers the normalized string's capacity.
            work.admit(attr.value.len())?;
            let value = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map(std::borrow::Cow::into_owned)
                .unwrap_or_default();
            if let Some(memory) = &mut work.memory {
                memory.shrink(attr.value.len().saturating_sub(value.capacity()) as u64);
            }
            work.push(&mut attrs, (key, value))?;
        }
        Ok(Self {
            name,
            attrs,
            children: Vec::new(),
        })
    }

    /// Attribute `name`.
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Child elements.
    fn nodes(&self) -> impl Iterator<Item = &Self> {
        self.children.iter().filter_map(|child| match child {
            Child::Node(node) => Some(node),
            Child::Text(_) => None,
        })
    }

    /// Child elements named `name`.
    fn children<'n>(&'n self, name: &'n str) -> impl Iterator<Item = &'n Self> {
        self.nodes().filter(move |node| node.name == name)
    }

    /// The first child element named `name`.
    fn child<'n>(&'n self, name: &'n str) -> Option<&'n Self> {
        self.children(name).next()
    }

    /// Find the first matching descendant without materializing a list.
    fn descendant(&self, name: &str) -> Option<&Self> {
        self.nodes().find_map(|node| {
            if node.name == name {
                Some(node)
            } else {
                node.descendant(name)
            }
        })
    }

    /// Visit matching descendants in document order without descending into
    /// a match or allocating a second list of all the paragraphs.
    ///
    /// # Errors
    /// Stops at the first failure returned by the consumer.
    fn visit(
        &self,
        name: &str,
        emit: &mut impl FnMut(&Self) -> Result<(), BuildError>,
    ) -> Result<(), BuildError> {
        for node in self.nodes() {
            if node.name == name {
                emit(node)?;
            } else {
                node.visit(name, emit)?;
            }
        }
        Ok(())
    }

    /// Whether this paragraph contributes text to a slide title.
    fn has_text(&self) -> bool {
        let mut present = false;
        self.runs(&mut |run| present |= !run.is_empty());
        present
    }

    /// Visit the XML paragraph's text, tabs and breaks in document order
    /// so counting bytes and copying text use the same traversal.
    fn runs(&self, emit: &mut impl FnMut(&str)) {
        for node in self.nodes() {
            match node.name.as_str() {
                "t" => {
                    for child in &node.children {
                        if let Child::Text(chars) = child {
                            emit(chars);
                        }
                    }
                }
                "tab" => emit("\t"),
                "br" | "cr" => emit("\n"),
                _ => node.runs(emit),
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
