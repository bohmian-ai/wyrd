//! Admission for JSON documents and stored canonical outputs. Strings and
//! containers acquire their backing storage from the caller's running charge.
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use wyrd_runtime::resources::{ByteCharge, LedgerRefusal};
use wyrd_spec::MediaFormat;
use wyrd_spec::card::verifier::extract::ExtractOutput;

/// Serde reports only its own errors. Keep the ledger refusal separately so
/// callers never classify resource pressure as malformed document content.
struct Decoder<'a> {
    /// Memory held by the decoded document.
    charge: &'a mut ByteCharge,
    /// First allocation the process could not admit.
    refusal: Option<LedgerRefusal>,
}

impl Decoder<'_> {
    /// Admit the next allocation before allocating or extending a container.
    ///
    /// # Errors
    /// Stops deserialization on ledger exhaustion.
    fn admit<E: Error>(&mut self, bytes: usize) -> Result<(), E> {
        self.charge.try_grow(bytes as u64).map_err(|error| {
            self.refusal = Some(error);
            E::custom(error)
        })
    }

    /// Double a full vector explicitly so the charge includes spare slots.
    ///
    /// # Errors
    /// Returns an error before growth when the ledger is full.
    fn push<T, E: Error>(&mut self, list: &mut Vec<T>, item: T, initial: usize) -> Result<(), E> {
        if list.len() == list.capacity() {
            let extra = list.capacity().max(initial);
            self.admit(extra * size_of::<T>())?;
            list.reserve_exact(extra);
        }
        list.push(item);
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for &mut Decoder<'_> {
    type Value = Value;

    /// Route every nested value through the same ledger.
    ///
    /// # Errors
    /// Stops on malformed input or refused memory.
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Value, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for &mut Decoder<'_> {
    type Value = Value;

    /// Describe the expected root or nested value.
    fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("a JSON value")
    }

    /// Null has no backing allocation.
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    /// Booleans are inline.
    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }
    /// Preserve signed integers without rounding.
    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }
    /// Preserve the full unsigned range.
    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }
    /// JSON numbers are finite.
    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    /// Admit keys and string values before copying from the input.
    ///
    /// # Errors
    /// Stops before allocating a refused string.
    fn visit_str<E: Error>(self, value: &str) -> Result<Value, E> {
        self.admit(value.len())?;
        Ok(Value::String(value.to_owned()))
    }

    /// Account for every array, including singleton arrays at any depth.
    ///
    /// # Errors
    /// Stops on invalid input or ledger exhaustion.
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(&mut *self)? {
            self.push(&mut items, item, 4)?;
        }
        Ok(Value::Array(items))
    }

    /// Size the ordered map once from the actual number of pairs. IndexMap
    /// stores a hash alongside each pair and a separate hashbrown table of
    /// indices. Allow a control byte per bucket and a trailing SIMD group.
    ///
    /// # Errors
    /// Stops on invalid input or ledger exhaustion.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut pairs = Vec::new();
        while let Some(key) = map.next_key_seed(&mut *self)? {
            let Value::String(key) = key else {
                return Err(A::Error::custom("expected a string key"));
            };
            let value = map.next_value_seed(&mut *self)?;
            // Temporary pairs coexist with the destination map. Grow from
            // one to avoid paying for unused entries in small objects.
            self.push(&mut pairs, (key, value), 1)?;
        }
        let count = pairs.len();
        if count == 0 {
            return Ok(Value::Object(Map::new()));
        }
        self.admit(map_bytes(count))?;
        let temporary = pairs.capacity() * size_of::<(String, Value)>();
        let mut object = Map::with_capacity(count);
        for (key, value) in pairs {
            object.insert(key, value);
        }
        self.charge.shrink(temporary as u64);
        Ok(Value::Object(object))
    }
}

/// Parse one complete JSON document with charged containers and strings.
///
/// # Errors
/// Separates admission failure from invalid JSON.
pub fn decode(
    bytes: &[u8],
    charge: &mut ByteCharge,
) -> Result<serde_json::Result<Value>, LedgerRefusal> {
    let mut decoder = Decoder {
        charge,
        refusal: None,
    };
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let result = decoder
        .deserialize(&mut de)
        .and_then(|value| de.end().map(|()| value));
    decoder.refusal.map_or(Ok(result), Err)
}

/// A fixed record in the stored contract. Borrow each field from the
/// charged object body, in contract order regardless of its wire order.
struct Fields<const N: usize>([&'static str; N]);

impl<'de, const N: usize> Visitor<'de> for Fields<N> {
    type Value = [&'de RawValue; N];

    /// Describe a canonical record in a type error.
    fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("an extraction record")
    }

    /// Read exactly the named fields without allocating keys or a map.
    ///
    /// # Errors
    /// Rejects missing, duplicate or unknown fields.
    ///
    /// # Panics
    /// Every slot is filled once all required fields have been checked.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut values = [None; N];
        while let Some(name) = map.next_key::<&str>()? {
            let Some(index) = self.0.iter().position(|&key| key == name) else {
                return Err(A::Error::custom("unknown extraction field"));
            };
            if values[index].is_some() {
                return Err(A::Error::duplicate_field(self.0[index]));
            }
            values[index] = Some(map.next_value()?);
        }
        if let Some(index) = values.iter().position(Option::is_none) {
            return Err(A::Error::missing_field(self.0[index]));
        }
        Ok(values.map(|value| value.expect("all required fields are present")))
    }
}

/// Read a named object without accepting positional array representations.
///
/// # Errors
/// Returns the record's shape or syntax error, including trailing data.
fn fields<'de, const N: usize>(
    bytes: &'de [u8],
    names: [&'static str; N],
) -> serde_json::Result<[&'de RawValue; N]> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let values = de.deserialize_map(Fields(names))?;
    de.end()?;
    Ok(values)
}

/// Count array elements without allocating indexes, text or nested values.
struct Length;

impl<'de> Visitor<'de> for Length {
    type Value = usize;

    /// Describe a typed collection in a type error.
    fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("an array")
    }

    /// Skip each element using the JSON parser so quoted commas remain text.
    ///
    /// # Errors
    /// Returns the parser error for invalid elements.
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<usize, A::Error> {
        let mut count = 0;
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
            count += 1;
        }
        Ok(count)
    }
}

/// Fill an already admitted array in wire order, borrowing one element at a time.
struct List<T, F> {
    /// Typed slots sized exactly for this array.
    items: Vec<T>,
    /// Decodes one element and accounts for its own nested allocations.
    read: F,
}

impl<'de, T, F: FnMut(&'de RawValue) -> serde_json::Result<T>> Visitor<'de> for List<T, F> {
    type Value = Vec<T>;

    /// Describe a typed collection in a type error.
    fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("an array")
    }

    /// Populate the final vector directly without retaining a wire tree.
    ///
    /// # Errors
    /// Propagates invalid elements and refused allocations.
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Vec<T>, A::Error> {
        while let Some(raw) = seq.next_element()? {
            self.items.push((self.read)(raw).map_err(A::Error::custom)?);
        }
        Ok(self.items)
    }
}

/// Reload one canonical output without buffering Serde's internally tagged
/// enums. Only a JSON document needs a retained JSON tree. Every other
/// format goes directly into its final typed containers.
///
/// # Errors
/// Returns ledger refusal separately from a malformed stored object.
pub fn reload(
    bytes: &[u8],
    format: MediaFormat,
    charge: &mut ByteCharge,
) -> Result<serde_json::Result<ExtractOutput>, LedgerRefusal> {
    let mut memory = charge.sibling();
    memory.try_grow(size_of::<ExtractOutput>() as u64)?;
    let mut decoder = Decoder {
        charge: &mut memory,
        refusal: None,
    };
    let result = decoder.output(bytes, format);
    if let Some(error) = decoder.refusal {
        return Err(error);
    }
    if result.is_ok() {
        charge.merge(memory);
    }
    Ok(result)
}

impl Decoder<'_> {
    /// Count slots before allocating. A row of 96 empty cells must not
    /// reserve 128 strings just because vector growth normally doubles.
    ///
    /// # Errors
    /// Returns a malformed array, invalid item or admission error.
    fn list<T>(
        &mut self,
        raw: &RawValue,
        mut read: impl FnMut(&mut Self, &RawValue) -> serde_json::Result<T>,
    ) -> serde_json::Result<Vec<T>> {
        let count = serde_json::Deserializer::from_str(raw.get()).deserialize_seq(Length)?;
        self.admit(count * size_of::<T>())?;
        serde_json::Deserializer::from_str(raw.get()).deserialize_seq(List {
            items: Vec::with_capacity(count),
            read: |item: &RawValue| read(self, item),
        })
    }

    /// Use the document string visitor to admit text before copying it.
    ///
    /// # Errors
    /// Rejects non-strings and refused memory.
    fn string(&mut self, raw: &RawValue) -> serde_json::Result<String> {
        let value = serde_json::Deserializer::from_str(raw.get()).deserialize_str(self)?;
        let Value::String(text) = value else {
            return Err(Error::custom("expected text"));
        };
        Ok(text)
    }

    /// Decode a required field that explicitly allows null.
    ///
    /// # Errors
    /// Propagates string and capacity errors.
    fn optional(&mut self, raw: &RawValue) -> serde_json::Result<Option<String>> {
        (raw.get() != "null").then(|| self.string(raw)).transpose()
    }

    /// Preserve row and cell boundaries for CSV, Word and PowerPoint.
    ///
    /// # Errors
    /// Rejects invalid rows, non-string cells and refused allocations.
    fn rows(&mut self, raw: &RawValue) -> serde_json::Result<Vec<Vec<String>>> {
        self.list(raw, |d, row| d.list(row, Self::string))
    }

    /// Dispatch the stored object only under its requested extraction profile.
    ///
    /// # Errors
    /// Rejects noncanonical records, a mismatched format or refused memory.
    fn output(&mut self, bytes: &[u8], format: MediaFormat) -> serde_json::Result<ExtractOutput> {
        use wyrd_spec::card::verifier::extract::{
            CellValue, DocxBlock, PdfPage, PptxSlide, Table, XlsxCell, XlsxSheet,
        };
        let payload = |name| {
            let [tag, value] = fields(bytes, ["format", name])?;
            if serde_json::from_str::<&str>(tag.get())? != format.as_str() {
                return Err(Error::custom("mismatched extraction format"));
            }
            Ok(value)
        };
        match format {
            MediaFormat::Json => Ok(ExtractOutput::Json {
                value: self.deserialize(&mut serde_json::Deserializer::from_str(
                    payload("value")?.get(),
                ))?,
            }),
            MediaFormat::Csv => Ok(ExtractOutput::Csv {
                rows: self.rows(payload("rows")?)?,
            }),
            MediaFormat::Text => Ok(ExtractOutput::Text {
                text: self.string(payload("text")?)?,
            }),
            MediaFormat::Markdown => Ok(ExtractOutput::Markdown {
                text: self.string(payload("text")?)?,
            }),
            MediaFormat::Html => Ok(ExtractOutput::Html {
                text: self.string(payload("text")?)?,
            }),
            MediaFormat::Pdf => Ok(ExtractOutput::Pdf {
                pages: self.list(payload("pages")?, |d, page| {
                    let [number, text] = fields(page.get().as_bytes(), ["number", "text"])?;
                    Ok(PdfPage {
                        number: serde_json::from_str(number.get())?,
                        text: d.string(text)?,
                    })
                })?,
            }),
            MediaFormat::Docx => Ok(ExtractOutput::Docx {
                blocks: self.list(payload("blocks")?, |d, block| {
                    /// Read the tag before selecting the required fields.
                    #[derive(serde::Deserialize)]
                    struct Block<'a> {
                        /// Word paragraph or table discriminator.
                        kind: &'a str,
                    }
                    let bytes = block.get().as_bytes();
                    match serde_json::from_slice::<Block>(bytes)?.kind {
                        "paragraph" => {
                            let [_, text, style] = fields(bytes, ["kind", "text", "style"])?;
                            Ok(DocxBlock::Paragraph {
                                text: d.string(text)?,
                                style: d.optional(style)?,
                            })
                        }
                        "table" => {
                            let [_, rows] = fields(bytes, ["kind", "rows"])?;
                            Ok(DocxBlock::Table {
                                rows: d.rows(rows)?,
                            })
                        }
                        _ => Err(Error::custom("unknown Word block")),
                    }
                })?,
            }),
            MediaFormat::Pptx => Ok(ExtractOutput::Pptx {
                slides: self.list(payload("slides")?, |d, slide| {
                    let [number, title, paragraphs, tables, notes] = fields(
                        slide.get().as_bytes(),
                        ["number", "title", "paragraphs", "tables", "notes"],
                    )?;
                    Ok(PptxSlide {
                        number: serde_json::from_str(number.get())?,
                        title: d.optional(title)?,
                        paragraphs: d.list(paragraphs, Self::string)?,
                        tables: d.list(tables, |d, table| {
                            let [rows] = fields(table.get().as_bytes(), ["rows"])?;
                            Ok(Table {
                                rows: d.rows(rows)?,
                            })
                        })?,
                        notes: d.string(notes)?,
                    })
                })?,
            }),
            MediaFormat::Xlsx => Ok(ExtractOutput::Xlsx {
                sheets: self.list(payload("sheets")?, |d, sheet| {
                    let [name, cells] = fields(sheet.get().as_bytes(), ["name", "cells"])?;
                    Ok(XlsxSheet {
                        name: d.string(name)?,
                        cells: d.list(cells, |d, cell| {
                            let [address, value, formula, error] = fields(
                                cell.get().as_bytes(),
                                ["address", "value", "formula", "error"],
                            )?;
                            let value = match d
                                .deserialize(&mut serde_json::Deserializer::from_str(value.get()))?
                            {
                                Value::Null => None,
                                Value::String(s) => Some(CellValue::String(s)),
                                Value::Number(n) => Some(CellValue::Number(n)),
                                Value::Bool(b) => Some(CellValue::Boolean(b)),
                                _ => return Err(Error::custom("invalid worksheet cell")),
                            };
                            Ok(XlsxCell {
                                address: d.string(address)?,
                                value,
                                formula: d.optional(formula)?,
                                error: d.optional(error)?,
                            })
                        })?,
                    })
                })?,
            }),
            _ => Err(Error::custom("unknown extraction format")),
        }
    }
}

/// Allocation for an ordered JSON map's entries, hash buckets and control bytes.
fn map_bytes(count: usize) -> usize {
    let buckets = (count * 8).div_ceil(7).max(4).next_power_of_two();
    count * size_of::<(usize, String, Value)>() + buckets * (size_of::<usize>() + 1) + 16
}

/// Project a charged extraction into the action's JSON contract. Strings and
/// parsed JSON move intact. Only new keys, tags and containers need admission.
struct Projection(ByteCharge);

impl Projection {
    /// Copy one static discriminator after admitting its bytes.
    ///
    /// # Errors
    /// Returns a refusal before the allocation.
    fn tag(&mut self, text: &str) -> Result<Value, LedgerRefusal> {
        self.0.try_grow(text.len() as u64)?;
        Ok(Value::String(text.to_owned()))
    }

    /// Build an object from already charged field values.
    ///
    /// # Errors
    /// Returns a refusal before allocating keys or map storage.
    fn object<const N: usize>(
        &mut self,
        fields: [(&str, Value); N],
    ) -> Result<Value, LedgerRefusal> {
        let keys: usize = fields.iter().map(|(name, _)| name.len()).sum();
        self.0.try_grow((map_bytes(N) + keys) as u64)?;
        let mut map = Map::with_capacity(N);
        for (key, value) in fields {
            map.insert(key.to_owned(), value);
        }
        Ok(Value::Object(map))
    }

    /// Hold both vector allocations until the typed slots have been consumed.
    ///
    /// # Errors
    /// Returns a refusal for the new slots or any child allocation.
    fn array<T>(
        &mut self,
        items: Vec<T>,
        mut project: impl FnMut(&mut Self, T) -> Result<Value, LedgerRefusal>,
    ) -> Result<Value, LedgerRefusal> {
        let released = items.capacity() * size_of::<T>();
        self.0.try_grow((items.len() * size_of::<Value>()) as u64)?;
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            values.push(project(self, item)?);
        }
        self.0.shrink(released as u64);
        Ok(Value::Array(values))
    }

    /// Move text cells into JSON arrays without copying their contents.
    ///
    /// # Errors
    /// Returns a refusal for the array slots.
    fn rows(&mut self, rows: Vec<Vec<String>>) -> Result<Value, LedgerRefusal> {
        self.array(rows, |p, row| {
            p.array(row, |_, text| Ok(Value::String(text)))
        })
    }

    /// Move the format-specific payload into the locked action envelope.
    ///
    /// # Errors
    /// Returns a refusal if the new representation cannot fit.
    fn project(mut self, output: ExtractOutput) -> Result<(Value, ByteCharge), LedgerRefusal> {
        use wyrd_spec::card::verifier::extract::{CellValue, DocxBlock};
        let (format, key, payload) = match output {
            ExtractOutput::Json { value } => ("json", "value", value),
            ExtractOutput::Text { text } => ("text", "text", text.into()),
            ExtractOutput::Markdown { text } => ("markdown", "text", text.into()),
            ExtractOutput::Html { text } => ("html", "text", text.into()),
            ExtractOutput::Csv { rows } => ("csv", "rows", self.rows(rows)?),
            ExtractOutput::Pdf { pages } => (
                "pdf",
                "pages",
                self.array(pages, |p, page| {
                    p.object([("number", page.number.into()), ("text", page.text.into())])
                })?,
            ),
            ExtractOutput::Docx { blocks } => (
                "docx",
                "blocks",
                self.array(blocks, |p, block| match block {
                    DocxBlock::Paragraph { text, style } => {
                        let kind = p.tag("paragraph")?;
                        p.object([
                            ("kind", kind),
                            ("text", text.into()),
                            ("style", style.into()),
                        ])
                    }
                    DocxBlock::Table { rows } => {
                        let kind = p.tag("table")?;
                        let rows = p.rows(rows)?;
                        p.object([("kind", kind), ("rows", rows)])
                    }
                })?,
            ),
            ExtractOutput::Pptx { slides } => (
                "pptx",
                "slides",
                self.array(slides, |p, slide| {
                    let paragraphs = p.array(slide.paragraphs, |_, text| Ok(text.into()))?;
                    let tables = p.array(slide.tables, |p, table| {
                        let rows = p.rows(table.rows)?;
                        p.object([("rows", rows)])
                    })?;
                    p.object([
                        ("number", slide.number.into()),
                        ("title", slide.title.into()),
                        ("paragraphs", paragraphs),
                        ("tables", tables),
                        ("notes", slide.notes.into()),
                    ])
                })?,
            ),
            ExtractOutput::Xlsx { sheets } => (
                "xlsx",
                "sheets",
                self.array(sheets, |p, sheet| {
                    let cells = p.array(sheet.cells, |p, cell| {
                        let value = match cell.value {
                            Some(CellValue::String(text)) => text.into(),
                            Some(CellValue::Number(number)) => Value::Number(number),
                            Some(CellValue::Boolean(flag)) => flag.into(),
                            None => Value::Null,
                        };
                        p.object([
                            ("address", cell.address.into()),
                            ("value", value),
                            ("formula", cell.formula.into()),
                            ("error", cell.error.into()),
                        ])
                    })?;
                    p.object([("name", sheet.name.into()), ("cells", cells)])
                })?,
            ),
        };
        let tag = self.tag(format)?;
        let value = self.object([("format", tag), (key, payload)])?;
        self.0
            .shrink((size_of::<ExtractOutput>() - size_of::<Value>()) as u64);
        Ok((value, self.0))
    }
}

/// Consume a fresh extraction and its exclusive output charge together.
/// The returned charge follows the JSON through the verification engine.
///
/// # Errors
/// Refuses growth before allocation and releases all partial output on failure.
pub fn action_value(
    output: ExtractOutput,
    charge: ByteCharge,
) -> Result<(Value, ByteCharge), LedgerRefusal> {
    Projection(charge).project(output)
}
