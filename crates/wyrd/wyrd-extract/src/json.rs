//! Admission for JSON documents and stored canonical outputs. Strings and
//! containers acquire their backing storage from the caller's running charge.
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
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
    /// String storage moved out of the temporary wire representation.
    moved: u64,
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
        moved: 0,
    };
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let result = decoder
        .deserialize(&mut de)
        .and_then(|value| de.end().map(|()| value));
    decoder.refusal.map_or(Ok(result), Err)
}

/// Borrow the JSON payload so the index envelope neither consumes a
/// document nesting level nor becomes part of its retained memory.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonDocument<'a> {
    /// The canonical format discriminator.
    format: &'a str,
    /// Original JSON value in the index object.
    #[serde(borrow)]
    value: &'a serde_json::value::RawValue,
}

/// Reload a canonical index without letting Serde buffer an internally
/// tagged enum before admission. JSON payloads go straight to the same
/// decoder used for source documents. Other formats move the strings from
/// the charged wire tree into their typed vectors, releasing the wire tree
/// when projection finishes.
///
/// # Errors
/// Returns ledger refusal separately from a malformed stored object.
pub fn reload(
    bytes: &[u8],
    format: MediaFormat,
    charge: &mut ByteCharge,
) -> Result<serde_json::Result<ExtractOutput>, LedgerRefusal> {
    charge.try_grow(size_of::<ExtractOutput>() as u64)?;
    if format == MediaFormat::Json {
        let document = match serde_json::from_slice::<JsonDocument>(bytes) {
            Ok(document) if document.format == "json" => document,
            Ok(_) => return Ok(Err(Error::custom("expected a JSON document"))),
            Err(error) => return Ok(Err(error)),
        };
        return Ok(decode(document.value.get().as_bytes(), charge)?
            .map(|value| ExtractOutput::Json { value }));
    }
    let before = charge.bytes();
    let mut root = match decode(bytes, charge)? {
        Ok(root) => root,
        Err(error) => return Ok(Err(error)),
    };
    let wire = charge.bytes() - before;
    let mut decoder = Decoder {
        charge,
        refusal: None,
        moved: 0,
    };
    let result = decoder.output(&mut root);
    drop(root);
    decoder.charge.shrink(wire - decoder.moved);
    decoder.refusal.map_or(Ok(result), Err)
}

/// Take a required field without cloning its allocation.
///
/// # Errors
/// Rejects missing fields and non-object values.
fn field(value: &mut Value, name: &str) -> serde_json::Result<Value> {
    value
        .get_mut(name)
        .map(Value::take)
        .ok_or_else(|| Error::custom(format!("missing {name}")))
}

impl Decoder<'_> {
    /// Allocate the typed slots before moving the wire elements.
    ///
    /// # Errors
    /// Stops on invalid shape or insufficient memory.
    fn list<T>(
        &mut self,
        value: Value,
        mut read: impl FnMut(&mut Self, Value) -> serde_json::Result<T>,
    ) -> serde_json::Result<Vec<T>> {
        let Value::Array(items) = value else {
            return Err(Error::custom("expected array"));
        };
        self.admit(items.len() * size_of::<T>())?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(read(self, item)?);
        }
        Ok(out)
    }

    /// Transfer the capacity of an owned string to the output.
    ///
    /// # Errors
    /// Rejects non-string values.
    fn string(&mut self, value: Value) -> serde_json::Result<String> {
        let Value::String(text) = value else {
            return Err(Error::custom("expected text"));
        };
        self.moved += text.capacity() as u64;
        Ok(text)
    }

    /// Project a table without flattening rows or cells.
    ///
    /// # Errors
    /// Stops on invalid rows or insufficient memory.
    fn rows(&mut self, value: Value) -> serde_json::Result<Vec<Vec<String>>> {
        self.list(value, |d, row| d.list(row, Self::string))
    }

    /// Rebuild the typed containers of a canonical document.
    ///
    /// # Errors
    /// Rejects unknown formats, malformed fields and refused allocations.
    fn output(&mut self, root: &mut Value) -> serde_json::Result<ExtractOutput> {
        use wyrd_spec::card::verifier::extract::{
            DocxBlock, PdfPage, PptxSlide, Table, XlsxCell, XlsxSheet,
        };
        let format = field(root, "format")?;
        match format.as_str() {
            Some("text") => Ok(ExtractOutput::Text {
                text: self.string(field(root, "text")?)?,
            }),
            Some("markdown") => Ok(ExtractOutput::Markdown {
                text: self.string(field(root, "text")?)?,
            }),
            Some("html") => Ok(ExtractOutput::Html {
                text: self.string(field(root, "text")?)?,
            }),
            Some("csv") => Ok(ExtractOutput::Csv {
                rows: self.rows(field(root, "rows")?)?,
            }),
            Some("pdf") => Ok(ExtractOutput::Pdf {
                pages: self.list(field(root, "pages")?, |d, mut page| {
                    Ok(PdfPage {
                        number: serde_json::from_value(field(&mut page, "number")?)?,
                        text: d.string(field(&mut page, "text")?)?,
                    })
                })?,
            }),
            Some("docx") => Ok(ExtractOutput::Docx {
                blocks: self.list(field(root, "blocks")?, |d, mut block| {
                    match field(&mut block, "kind")?.as_str() {
                        Some("paragraph") => Ok(DocxBlock::Paragraph {
                            text: d.string(field(&mut block, "text")?)?,
                            style: d.optional(field(&mut block, "style")?)?,
                        }),
                        Some("table") => Ok(DocxBlock::Table {
                            rows: d.rows(field(&mut block, "rows")?)?,
                        }),
                        _ => Err(Error::custom("unknown paragraph or table")),
                    }
                })?,
            }),
            Some("pptx") => Ok(ExtractOutput::Pptx {
                slides: self.list(field(root, "slides")?, |d, mut slide| {
                    Ok(PptxSlide {
                        number: serde_json::from_value(field(&mut slide, "number")?)?,
                        title: d.optional(field(&mut slide, "title")?)?,
                        paragraphs: d.list(field(&mut slide, "paragraphs")?, Self::string)?,
                        tables: d.list(field(&mut slide, "tables")?, |d, mut table| {
                            Ok(Table {
                                rows: d.rows(field(&mut table, "rows")?)?,
                            })
                        })?,
                        notes: d.string(field(&mut slide, "notes")?)?,
                    })
                })?,
            }),
            Some("xlsx") => Ok(ExtractOutput::Xlsx {
                sheets: self.list(field(root, "sheets")?, |d, mut sheet| {
                    Ok(XlsxSheet {
                        name: d.string(field(&mut sheet, "name")?)?,
                        cells: d.list(field(&mut sheet, "cells")?, |d, mut cell| {
                            let value = field(&mut cell, "value")?;
                            if let Value::String(text) = &value {
                                d.moved += text.capacity() as u64;
                            }
                            Ok(XlsxCell {
                                address: d.string(field(&mut cell, "address")?)?,
                                value: serde_json::from_value(value)?,
                                formula: d.optional(field(&mut cell, "formula")?)?,
                                error: d.optional(field(&mut cell, "error")?)?,
                            })
                        })?,
                    })
                })?,
            }),
            _ => Err(Error::custom("unknown extraction format")),
        }
    }

    /// Move a nullable string into the output.
    ///
    /// # Errors
    /// Rejects a malformed string.
    fn optional(&mut self, value: Value) -> serde_json::Result<Option<String>> {
        if value.is_null() {
            Ok(None)
        } else {
            self.string(value).map(Some)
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
