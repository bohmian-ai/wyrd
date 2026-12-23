//! Citable text projected from a borrowed canonical document.

use std::fmt::{self, Write as _};

use serde_json::Value;
use wyrd_runtime::resources::{ByteCharge, LedgerRefusal};
use wyrd_spec::card::verifier::extract::{CellValue, DocxBlock, ExtractOutput};
use wyrd_spec::verification::execution::Locator;

/// A list of original locations and their text, admitted as it grows.
/// The caller keeps the charge with any buffers it moves into a response.
#[derive(Debug)]
pub struct Units {
    /// Every locator and text buffer belongs to this projection.
    items: Vec<(Locator, String)>,
    /// Vector capacity plus all owned pointer and text bytes.
    memory: ByteCharge,
}

impl Units {
    /// Start a projection on the caller's ledger.
    #[must_use]
    pub const fn new(memory: ByteCharge) -> Self {
        Self {
            items: Vec::new(),
            memory,
        }
    }

    /// Borrow locations without releasing their memory.
    #[must_use]
    pub fn items(&self) -> &[(Locator, String)] {
        &self.items
    }

    /// Move the buffers and their charge together to the next owner.
    #[must_use]
    pub fn into_parts(self) -> (Vec<(Locator, String)>, ByteCharge) {
        (self.items, self.memory)
    }

    /// Admit a new slot before the vector can grow.
    ///
    /// # Errors
    /// Returns the ledger refusal when the next capacity does not fit.
    fn push(&mut self, locator: Locator, text: String) -> Result<(), LedgerRefusal> {
        if self.items.len() == self.items.capacity() {
            let extra = self.items.len().max(1);
            self.memory
                .try_grow((extra * size_of::<(Locator, String)>()) as u64)?;
            self.items.reserve_exact(extra);
        }
        self.items.push((locator, text));
        Ok(())
    }

    /// Append image pages, which have locations but no extracted text.
    ///
    /// # Errors
    /// Returns the ledger refusal on growth.
    pub fn pages(&mut self, count: u32) -> Result<(), LedgerRefusal> {
        for page in 1..=count {
            self.push(Locator::Page(page), String::new())?;
        }
        Ok(())
    }

    /// Append actual source lines after any native units.
    ///
    /// # Errors
    /// Returns the ledger refusal before growing a buffer.
    pub fn lines(&mut self, source: &str) -> Result<(), LedgerRefusal> {
        for (locator, line) in lines(source) {
            self.memory.try_grow(line.len() as u64)?;
            self.push(locator, line.to_owned())?;
        }
        Ok(())
    }

    /// Project native fields directly, preserving the canonical JSON paths
    /// without building an intermediate copy of an Office document.
    ///
    /// # Errors
    /// Returns the ledger refusal before allocating a unit that cannot fit.
    pub fn document(&mut self, output: &ExtractOutput, source: &[u8]) -> Result<(), LedgerRefusal> {
        match output {
            ExtractOutput::Pdf { pages } => {
                for page in pages {
                    self.memory.try_grow(page.text.len() as u64)?;
                    self.push(Locator::Page(page.number), page.text.clone())?;
                }
            }
            ExtractOutput::Pptx { slides } => {
                for slide in slides {
                    let parts = slide
                        .title
                        .iter()
                        .chain(&slide.paragraphs)
                        .chain(
                            slide
                                .tables
                                .iter()
                                .flat_map(|table| table.rows.iter().flatten()),
                        )
                        .chain(std::iter::once(&slide.notes));
                    let size = parts.clone().map(|text| text.len() + 1).sum::<usize>() - 1;
                    self.memory.try_grow(size as u64)?;
                    let mut text = String::with_capacity(size);
                    for (i, part) in parts.enumerate() {
                        if i != 0 {
                            text.push('\n');
                        }
                        text.push_str(part);
                    }
                    text.truncate(text.trim_end().len());
                    self.push(Locator::Slide(slide.number), text)?;
                }
            }
            ExtractOutput::Docx { blocks } => {
                if blocks.is_empty() {
                    self.field("/blocks", "")?;
                }
                for (i, block) in blocks.iter().enumerate() {
                    match block {
                        DocxBlock::Paragraph { text, .. } => {
                            self.field(format_args!("/blocks/{i}/text"), text)?;
                        }
                        DocxBlock::Table { rows } => {
                            if rows.is_empty() {
                                self.field(format_args!("/blocks/{i}/rows"), "")?;
                            }
                            for (r, row) in rows.iter().enumerate() {
                                if row.is_empty() {
                                    self.field(format_args!("/blocks/{i}/rows/{r}"), "")?;
                                }
                                for (c, text) in row.iter().enumerate() {
                                    self.field(format_args!("/blocks/{i}/rows/{r}/{c}"), text)?;
                                }
                            }
                        }
                    }
                }
            }
            ExtractOutput::Xlsx { sheets } => {
                if sheets.is_empty() {
                    self.field("/sheets", "")?;
                }
                for (i, sheet) in sheets.iter().enumerate() {
                    self.field(format_args!("/sheets/{i}/name"), &sheet.name)?;
                    if sheet.cells.is_empty() {
                        self.field(format_args!("/sheets/{i}/cells"), "")?;
                    }
                    for (c, cell) in sheet.cells.iter().enumerate() {
                        let path = format_args!("/sheets/{i}/cells/{c}");
                        self.field(format_args!("{path}/address"), &cell.address)?;
                        let value: &dyn fmt::Display = match &cell.value {
                            Some(CellValue::String(text)) => text,
                            Some(CellValue::Boolean(flag)) => flag,
                            Some(CellValue::Number(number)) => number,
                            None => &"",
                        };
                        self.field(format_args!("{path}/value"), value)?;
                        self.field(
                            format_args!("{path}/formula"),
                            cell.formula.as_deref().unwrap_or_default(),
                        )?;
                        self.field(
                            format_args!("{path}/error"),
                            cell.error.as_deref().unwrap_or_default(),
                        )?;
                    }
                }
            }
            ExtractOutput::Json { value } => self.json(value, "")?,
            ExtractOutput::Csv { .. }
            | ExtractOutput::Text { .. }
            | ExtractOutput::Markdown { .. }
            | ExtractOutput::Html { .. } => {
                // Each of these formats has already passed UTF-8 validation.
                if let Ok(text) = std::str::from_utf8(source) {
                    self.lines(text)?;
                }
            }
        }
        Ok(())
    }

    /// Append JSON leaves under the original pointer of a selected mount.
    /// Ancestors are borrowed until a leaf needs its own pointer.
    ///
    /// # Errors
    /// Returns the ledger refusal before copying a pointer or scalar.
    pub fn json(&mut self, value: &Value, prefix: &str) -> Result<(), LedgerRefusal> {
        self.leaves(value, format_args!("{prefix}"))
    }

    /// Walk nested values without allocating intermediate path strings.
    ///
    /// # Errors
    /// Propagates refusals from the leaf buffers.
    fn leaves(&mut self, value: &Value, path: fmt::Arguments<'_>) -> Result<(), LedgerRefusal> {
        match value {
            Value::Object(map) if !map.is_empty() => {
                for (key, child) in map {
                    self.leaves(child, format_args!("{path}/{}", Token(key)))?;
                }
            }
            Value::Array(array) if !array.is_empty() => {
                for (index, child) in array.iter().enumerate() {
                    self.leaves(child, format_args!("{path}/{index}"))?;
                }
            }
            Value::String(text) => self.field(path, text)?,
            Value::Number(number) => self.field(path, number)?,
            Value::Bool(flag) => self.field(path, flag)?,
            Value::Null | Value::Array(_) | Value::Object(_) => self.field(path, "")?,
        }
        Ok(())
    }

    /// Render one admitted pointer and scalar, including empty locations.
    ///
    /// # Errors
    /// Returns a ledger refusal if either buffer or the vector cannot grow.
    fn field(
        &mut self,
        path: impl fmt::Display,
        text: impl fmt::Display,
    ) -> Result<(), LedgerRefusal> {
        let pointer = self.render(path)?;
        let text = self.render(text)?;
        self.push(Locator::JsonPointer(pointer), text)
    }

    /// Measure the exact UTF-8 representation before allocating it.
    ///
    /// # Errors
    /// Returns a ledger refusal if the rendered bytes do not fit.
    ///
    /// # Panics
    /// Panics if a primitive field fails to format into an infallible writer.
    fn render(&mut self, value: impl fmt::Display) -> Result<String, LedgerRefusal> {
        let mut size = Length(0);
        write!(size, "{value}").expect("field length writer is infallible");
        self.memory.try_grow(size.0 as u64)?;
        let mut out = String::with_capacity(size.0);
        write!(out, "{value}").expect("String accepts every field");
        Ok(out)
    }
}

/// A borrowed RFC 6901 pointer token.
struct Token<'a>(&'a str);

impl fmt::Display for Token<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut rest = self.0;
        while let Some(at) = rest.find(['~', '/']) {
            out.write_str(&rest[..at])?;
            out.write_str(if rest.as_bytes()[at] == b'~' {
                "~0"
            } else {
                "~1"
            })?;
            rest = &rest[at + 1..];
        }
        out.write_str(rest)
    }
}

/// Byte count of a formatted location or scalar.
struct Length(usize);

impl fmt::Write for Length {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0 += text.len();
        Ok(())
    }
}

/// Actual source lines with one-based inclusive locators, lent without copying.
pub fn lines(text: &str) -> impl Iterator<Item = (Locator, &str)> {
    text.lines().enumerate().map(|(index, line)| {
        let number = u32::try_from(index + 1).unwrap_or(u32::MAX);
        (
            Locator::Lines {
                start: number,
                end: number,
            },
            line,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wyrd_runtime::resources::ByteLedger;

    /// Admission happens between measuring a field and copying it. A refused
    /// field never reaches the output writer, even after a partial projection.
    ///
    /// # Panics
    /// Panics if the refused field is copied or any charge leaks.
    #[test]
    fn admission_precedes_pointer_copy() {
        let ledger = ByteLedger::new(256);
        let mut units = Units::new(ledger.empty_charge());
        units.lines("ready").expect("one line fits");
        let writes = std::cell::Cell::new(0);
        let text = "x".repeat(256);
        let field = std::fmt::from_fn(|out| {
            writes.set(writes.get() + 1);
            out.write_str(&text)
        });
        assert!(units.render(field).is_err());
        assert_eq!(writes.get(), 1);
        drop(units);
        assert_eq!(ledger.used(), 0);
    }
}
