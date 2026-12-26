//! The selection half of `artifacts.open`, and the opaque cursors that
//! continue `artifacts.list_files` and table opens.
//!
//! [`Invocation`](super::tools) resolves a source to verified bytes, its
//! digest, and its original; [`Selection::read`] turns those bytes into the
//! bounded content the model sees. Images pass through unchanged when they
//! fit the media budget, and are otherwise decoded, cropped, and shrunk;
//! tables stream to a bounded run of projected rows; text returns whole
//! located units up to the result budget, refusing a unit that alone
//! exceeds it rather than cutting it. A cursor is bound to the exact source
//! digest, or Artifact UID and prefix, that issued it, so it never continues
//! a different file or listing.

use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use skald_spec::{MediaFormat, MediaKind, MediaRef, MediaSource};
use skald_tool::ToolError;
use vala_verify_agent::tool_error;
use vala_verify_eval::BlockError;
use wyrd_extract::{ExtractError, ExtractLimits, Extraction, Image, TableSlice, Units};
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::error::WyrdError;
use wyrd_spec::registry::{
    ArtifactSelection, CardFilePreview, DEFAULT_PAGE, ImageSelection, MAX_PAGE, OpenedContent,
    OpenedImage, OpenedTable, OpenedText, PreviewMedia, ReadKind, TableRow, TableSelection,
    TextSelection, TextUnit,
};
use wyrd_spec::verification::execution::Locator;

use super::index::TenantIndex;
use super::tools::host_stop;

/// Most pixels an image is decoded with: 16 megapixels, 64 MiB as RGBA.
const MAX_DECODED_PIXELS: u64 = 16 * 1024 * 1024;

/// Bytes reserved beside the media for the result's own JSON.
const RESULT_ENVELOPE_BYTES: usize = 4096;

/// What one selection of a source read.
pub(super) struct Selected {
    /// The selection as read.
    pub(super) selection: ArtifactSelection,
    /// The content the result carries.
    pub(super) content: OpenedContent,
    /// The image the model sees beside the result, if any.
    pub(super) media: Option<MediaRef>,
    /// The cursor continuing this selection, if more follows.
    pub(super) next_cursor: Option<String>,
    /// What the read could not show.
    pub(super) limitations: Vec<String>,
    /// Where each citable part of `content` is in the source, in content
    /// order: the image's page or crop, each table row, or each text unit.
    pub(super) located: Vec<Locator>,
    /// Process memory `content` and `media` hold. The caller keeps it for
    /// as long as it keeps them, or hands it on with them, growing it by
    /// any reference IDs it adds to `content`.
    pub(super) charge: ByteCharge,
}

/// One requested selection of a source whose bytes and digest are known.
pub(super) struct Selection<'a> {
    /// Hosted original documents use their execution's index. Standalone
    /// previews, external handles and scratch files are never persisted.
    pub(super) index: Option<&'a TenantIndex>,
    /// The source's verified bytes.
    pub(super) bytes: &'a [u8],
    /// SHA-256 of `bytes`.
    pub(super) sha256: Sha256Hex,
    /// The format the source is read as.
    pub(super) format: Option<MediaFormat>,
    /// Encoded result bytes the call may return, media included.
    pub(super) result_max_bytes: usize,
    /// The archive and extraction limits documents and workbooks read under.
    pub(super) limits: ExtractLimits,
    /// The process memory ledger the read's working buffers are charged to
    /// before they are allocated; the source bytes' own charge is the
    /// caller's to hold beside them.
    pub(super) memory: &'a ByteLedger,
}

impl Selection<'_> {
    /// Read `selection` of the source.
    ///
    /// # Errors
    /// Returns a Validation refusal for a selection the format cannot
    /// serve, a crop outside the image, a missing page, sheet, or column, a
    /// cursor issued for another source, a text unit larger than the result
    /// limit, or bytes that do not read as the format, and a busy host stop
    /// when process memory cannot hold the read's working buffers now.
    pub(super) fn read(&self, selection: ArtifactSelection) -> Result<Selected, ToolError> {
        match selection {
            ArtifactSelection::Image(image) => self.image(image),
            ArtifactSelection::Table(table) => self.table(table),
            ArtifactSelection::Text(text) => self.text(text),
            ArtifactSelection::Auto => match ReadKind::of(self.format).first() {
                Some(ReadKind::Image) => self.image(ImageSelection::default()),
                Some(ReadKind::Table) => self.table(TableSelection::default()),
                Some(ReadKind::Text) => self.text(TextSelection::default()),
                None => Err(unsupported("an auto", self.format)),
            },
        }
    }

    /// Pixels of an image or one PDF page: an uncropped PNG's or JPEG's
    /// original bytes when within the media budget, otherwise the decoded
    /// page (a GIF frame, a TIFF image, or a rendered PDF page) or its crop,
    /// re-encoded as PNG and shrunk by the smallest whole factor that fits.
    ///
    /// # Errors
    /// See [`Self::read`].
    fn image(&self, selection: ImageSelection) -> Result<Selected, ToolError> {
        let format = match self.format {
            Some(
                format @ (MediaFormat::Png
                | MediaFormat::Jpeg
                | MediaFormat::Gif
                | MediaFormat::Tiff
                | MediaFormat::Pdf),
            ) => format,
            other => return Err(unsupported("image", other)),
        };
        let budget = self.result_max_bytes.saturating_sub(RESULT_ENVELOPE_BYTES) / 4 * 3;
        let mut limitations = Vec::new();
        let page = selection.page.unwrap_or(1);
        // Reading a PDF's page size parses the document from its own copy of
        // the bytes, as rendering does again, so that copy and the parser's
        // state are admitted before either is allocated.
        let mut working = self.charge(if format == MediaFormat::Pdf {
            2 * self.bytes.len() as u64
        } else {
            0
        })?;
        let (width, height) =
            Image::dimensions(self.bytes, format, page).map_err(|error| match format {
                MediaFormat::Png | MediaFormat::Jpeg => unreadable(error),
                _ => refused("image_page", "selection", error.0),
            })?;
        let pixels = (u64::from(width) * u64::from(height)).min(MAX_DECODED_PIXELS);
        let passes = selection.crop.is_none()
            && page == 1
            && matches!(format, MediaFormat::Png | MediaFormat::Jpeg)
            && self.bytes.len() <= budget;
        // A pass-through holds only its base64; a decode holds the RGBA
        // canvas and one more canvas (a GIF's restore copy, or the crop and
        // its shrink), then a PNG and its base64 within the result limit.
        working
            .try_grow(if passes {
                self.result_max_bytes as u64
            } else {
                pixels * 8 + 2 * self.result_max_bytes as u64
            })
            .map_err(|_| busy())?;
        let (encoded, width, height, mime) = if passes {
            (
                base64::engine::general_purpose::STANDARD.encode(self.bytes),
                width,
                height,
                mime(format),
            )
        } else {
            let decoded = Image::decode(self.bytes, format, page, MAX_DECODED_PIXELS)
                .map_err(|error| refused("image_page", "selection", error.0))?;
            let region = match selection.crop {
                Some(crop) => decoded
                    .crop(crop.x, crop.y, crop.width, crop.height)
                    .map_err(|error| refused("image_crop", "selection", error.0))?,
                None => decoded,
            };
            let (mut factor, mut encoded) = (1, region.png().map_err(unreadable)?);
            while encoded.len() > budget && (region.width > factor || region.height > factor) {
                factor *= 2;
                encoded = region.shrink(factor).png().map_err(unreadable)?;
            }
            if encoded.len() > budget {
                return Err(refused(
                    "image_budget",
                    "selection",
                    "the image cannot fit the tool result limit; select a smaller crop".to_owned(),
                ));
            }
            if factor > 1 {
                limitations.push(format!(
                    "downscaled {factor}x from {} x {} pixels to fit the tool result limit; \
                     crop a region to see it at full resolution",
                    region.width, region.height
                ));
            }
            (
                base64::engine::general_purpose::STANDARD.encode(encoded),
                region.width.div_ceil(factor),
                region.height.div_ceil(factor),
                "image/png",
            )
        };
        // A PDF crop is in rendered pixels, not the page coordinates a
        // region names, so a PDF page is cited whole.
        let located = match selection.crop {
            Some(crop) if format != MediaFormat::Pdf => Locator::Region {
                page,
                x: crop.x as f32,
                y: crop.y as f32,
                width: crop.width as f32,
                height: crop.height as f32,
            },
            _ => Locator::Page(page),
        };
        let charge = kept_charge(working, encoded.len() as u64)?;
        Ok(Selected {
            selection: ArtifactSelection::Image(selection),
            content: OpenedContent::Image(OpenedImage {
                width,
                height,
                mime_type: mime.to_owned(),
                reference: None,
            }),
            media: Some(MediaRef {
                kind: MediaKind::Image,
                source: MediaSource::Base64 {
                    mime_type: mime.to_owned(),
                    data: encoded,
                },
            }),
            next_cursor: None,
            limitations,
            located: vec![located],
            charge,
        })
    }

    /// A bounded run of a CSV table's, or one XLSX sheet's, projected rows.
    ///
    /// # Errors
    /// See [`Self::read`].
    fn table(&self, selection: TableSelection) -> Result<Selected, ToolError> {
        let xlsx = match self.format {
            Some(MediaFormat::Csv) if selection.sheet.is_some() => {
                return Err(refused(
                    "table_selection",
                    "selection",
                    "a CSV file has no sheets; omit sheet".to_owned(),
                ));
            }
            Some(MediaFormat::Csv) => false,
            Some(MediaFormat::Xlsx) => true,
            other => return Err(unsupported("table", other)),
        };
        // The table reader loads one workbook sheet directly through calamine.
        let sheet = if xlsx {
            self.limits.extract_text_max_bytes as u64
        } else {
            0
        };
        let working = self.charge(sheet + self.result_max_bytes as u64)?;
        let position = match &selection.cursor {
            Some(cursor) => {
                if selection.columns.is_some()
                    || selection.limit.is_some()
                    || selection.sheet.is_some()
                {
                    return Err(refused(
                        "table_cursor",
                        "selection",
                        "a cursor carries its sheet, columns, and limit; send the cursor alone"
                            .to_owned(),
                    ));
                }
                let position: TablePosition = decode_cursor(cursor)?;
                if position.row < 2 || page(Some(position.limit)) != position.limit {
                    return Err(refused(
                        "table_cursor",
                        "selection",
                        "the cursor is not one this tool issued; pass a next_cursor unchanged"
                            .to_owned(),
                    ));
                }
                if position.sha256 != self.sha256 {
                    return Err(refused(
                        "table_cursor",
                        "selection",
                        "the cursor continues a different file or version; open it again"
                            .to_owned(),
                    ));
                }
                position
            }
            None => TablePosition {
                sha256: self.sha256,
                sheet: selection.sheet.clone(),
                columns: selection.columns.clone(),
                limit: page(selection.limit),
                row: 2,
            },
        };
        let (columns, row, limit) = (
            position.columns.as_deref(),
            position.row,
            position.limit as usize,
        );
        let slice = if xlsx {
            TableSlice::xlsx(
                self.bytes,
                &self.limits,
                position.sheet.as_deref(),
                columns,
                row,
                limit,
            )
        } else {
            TableSlice::csv(self.bytes, columns, row, limit)
        }
        .map_err(|error| refused("table_selection", "selection", error.0))?;
        let next_cursor = slice.next_row.map(|row| {
            encode_cursor(&TablePosition {
                row,
                ..position.clone()
            })
        });
        let held = slice
            .columns
            .iter()
            .chain(slice.rows.iter().flat_map(|(_, _, cells)| cells))
            .map(String::len)
            .sum::<usize>();
        let charge = kept_charge(working, held as u64)?;
        let (located, rows) = slice
            .rows
            .into_iter()
            .map(|(row, located, cells)| {
                let row = TableRow {
                    row,
                    cells,
                    reference: None,
                };
                (located, row)
            })
            .unzip();
        Ok(Selected {
            selection: ArtifactSelection::Table(selection),
            content: OpenedContent::Table(OpenedTable {
                columns: slice.columns,
                rows,
            }),
            media: None,
            next_cursor,
            limitations: Vec::new(),
            located,
            charge,
        })
    }
}

impl Selection<'_> {
    /// Whole located units of a text-readable source, from a start unit or
    /// one document page, up to the page size and the result budget.
    ///
    /// Line formats stream their lines, keeping only the selected ones;
    /// documents and workbooks extract under the extraction limits into the
    /// units citations locate.
    ///
    /// # Errors
    /// See [`Self::read`].
    fn text(&self, selection: TextSelection) -> Result<Selected, ToolError> {
        if !ReadKind::of(self.format).contains(&ReadKind::Text) {
            return Err(unsupported("text", self.format));
        }
        let lines = matches!(
            self.format,
            None | Some(
                MediaFormat::Text | MediaFormat::Markdown | MediaFormat::Csv | MediaFormat::Html
            )
        );
        let mut working = self.charge(self.result_max_bytes as u64)?;
        let ranged = selection.start.is_some() || selection.limit.is_some();
        let position = match (&selection.cursor, selection.page) {
            (Some(_), _) if ranged || selection.page.is_some() => {
                return Err(refused(
                    "text_cursor",
                    "selection",
                    "a cursor carries its position and limit; send the cursor alone".to_owned(),
                ));
            }
            (Some(cursor), None) => {
                let position: TextPosition = decode_cursor(cursor)?;
                if position.start < 1 || page(Some(position.limit)) != position.limit {
                    return Err(refused(
                        "text_cursor",
                        "selection",
                        "the cursor is not one this tool issued; pass a next_cursor unchanged"
                            .to_owned(),
                    ));
                }
                if position.sha256 != self.sha256 {
                    return Err(refused(
                        "text_cursor",
                        "selection",
                        "the cursor continues a different file or version; open it again"
                            .to_owned(),
                    ));
                }
                position
            }
            (None, Some(_)) if ranged => {
                return Err(refused(
                    "text_selection",
                    "selection",
                    "a page is read whole; omit start and limit".to_owned(),
                ));
            }
            _ => TextPosition {
                sha256: self.sha256,
                start: selection.start.unwrap_or(1).max(1),
                limit: page(selection.limit),
            },
        };
        let format = self.format.unwrap_or(MediaFormat::Text);
        let (found, more) = if let Some(number) = selection.page {
            let wanted = match format {
                MediaFormat::Pdf => Locator::Page(number),
                MediaFormat::Pptx => Locator::Slide(number),
                other => {
                    return Err(refused(
                        "text_selection",
                        "selection",
                        format!("{other} has no pages; select a start and limit instead"),
                    ));
                }
            };
            let mut units = self.extracted(format, &mut working)?;
            units.retain(|(locator, _)| *locator == wanted);
            if units.is_empty() {
                return Err(refused(
                    "text_selection",
                    "selection",
                    format!("the document has no page {number}"),
                ));
            }
            (units, false)
        } else {
            let skip = position.start as usize - 1;
            let take = position.limit as usize;
            if lines {
                let text = std::str::from_utf8(self.bytes).map_err(|error| {
                    refused(
                        "source_format",
                        "source",
                        format!("the file is not UTF-8: {error}"),
                    )
                })?;
                let mut lines = wyrd_extract::lines(text).skip(skip);
                let mut found = Vec::new();
                for (locator, line) in lines.by_ref().take(take) {
                    working
                        .try_grow((line.len() + size_of::<(Locator, String)>()) as u64)
                        .map_err(|_| busy())?;
                    found.reserve_exact(1);
                    found.push((locator, line.to_owned()));
                }
                (found, lines.next().is_some())
            } else {
                let mut all = self.extracted(format, &mut working)?;
                all.drain(..skip.min(all.len()));
                let more = all.len() > take;
                all.truncate(take);
                (all, more)
            }
        };
        let budget = self.result_max_bytes.saturating_sub(RESULT_ENVELOPE_BYTES);
        let (mut spent, mut stopped) = (0_usize, false);
        working
            .try_grow((found.len() * size_of::<TextUnit>()) as u64)
            .map_err(|_| busy())?;
        let mut kept = Vec::with_capacity(found.len());
        for (locator, text) in found {
            let unit = TextUnit {
                locator,
                text,
                reference: None,
            };
            let size = usize::try_from(crate::encoded_len(&unit, false))
                .unwrap_or(usize::MAX)
                .saturating_add(REFERENCE_BYTES);
            if spent.saturating_add(size) > budget {
                stopped = true;
                break;
            }
            spent += size;
            kept.push(unit);
        }
        if stopped && kept.is_empty() {
            return Err(refused(
                "result_limit",
                "selection",
                format!(
                    "the next text unit exceeds the {}-byte tool result limit and is never \
                     cut; read it with fs.read or code.run instead",
                    self.result_max_bytes
                ),
            ));
        }
        let read = u32::try_from(kept.len()).unwrap_or(u32::MAX);
        let next_cursor = (selection.page.is_none() && (more || stopped)).then(|| {
            encode_cursor(&TextPosition {
                start: position.start.saturating_add(read),
                ..position.clone()
            })
        });
        let mut held = kept.capacity() * size_of::<TextUnit>() + kept.len() * size_of::<Locator>();
        for unit in &kept {
            held += unit.text.capacity();
            if let Locator::JsonPointer(pointer) = &unit.locator {
                held += pointer.capacity() + pointer.len();
            }
        }
        let charge = kept_charge(working, held as u64)?;
        Ok(Selected {
            selection: ArtifactSelection::Text(selection),
            located: kept.iter().map(|unit| unit.locator.clone()).collect(),
            content: OpenedContent::Text(OpenedText { units: kept }),
            media: None,
            next_cursor,
            limitations: Vec::new(),
            charge,
        })
    }

    /// The located units the extractor reads from a document or workbook.
    ///
    /// # Errors
    /// Returns a busy host stop if the extraction cannot grow, or a
    /// `source_format` refusal for bytes the extractor refuses.
    fn extracted(
        &self,
        format: MediaFormat,
        working: &mut ByteCharge,
    ) -> Result<Vec<(Locator, String)>, ToolError> {
        let mut units = Units::new(working.sibling());
        // Server Citation Index, REQ-001 and “Boundaries and acceptance”:
        // opening an original can be its first extraction in verification.
        // Only a memory miss may read storage, and only a cold build may write.
        if let Some(index) = self.index {
            let indexed = index
                .output(self.bytes, format)
                .map_err(host_stop)?
                .map_err(unreadable)?;
            units
                .document(&indexed.output, self.bytes)
                .map_err(|_| busy())?;
        } else {
            let output = Extraction::charged(&self.limits, working)
                .run_charged(self.bytes, format)
                .map_err(|_| busy())?
                .map_err(unreadable)?;
            units.document(&output, self.bytes).map_err(|_| busy())?;
        }
        let (items, memory) = units.into_parts();
        working.merge(memory);
        Ok(items)
    }

    /// A charge of `bytes` of process memory, held while the read's
    /// working buffers live.
    ///
    /// # Errors
    /// Returns a busy host stop, which ends the Agent step for a later
    /// attempt rather than answering the model, when the ledger cannot
    /// hold `bytes` now.
    fn charge(&self, bytes: u64) -> Result<ByteCharge, ToolError> {
        self.memory.try_charge(bytes).map_err(|_| busy())
    }
}

/// `working`, shrunk, or grown, to the `bytes` a selection's returned
/// content keeps once its working buffers are freed, so the charge moves
/// on with the content rather than returning while the content lives.
///
/// # Errors
/// Returns a busy host stop when the ledger cannot hold growth now.
fn kept_charge(mut working: ByteCharge, bytes: u64) -> Result<ByteCharge, ToolError> {
    match working.bytes().checked_sub(bytes) {
        Some(freed) => working.shrink(freed),
        None => working
            .try_grow(bytes - working.bytes())
            .map_err(|_| busy())?,
    }
    Ok(working)
}

/// The busy host stop of a selection, or the references issued for it,
/// process memory cannot hold now, which ends the Agent step for a later
/// attempt rather than answering the model.
pub(super) fn busy() -> ToolError {
    host_stop(BlockError::Busy {
        reason: "process memory cannot hold the artifacts.open selection now".to_owned(),
    })
}

/// Process memory the content one Agent step attempt delivered to its model
/// holds: the pixels, cells, and text its opens and remote tool images
/// returned, which the model's conversation keeps until the attempt ends.
/// Each selection's charge moves here with its content and returns when
/// the attempt's tool state drops, however the attempt ends.
#[derive(Debug, Default)]
pub(super) struct Delivered(std::sync::Mutex<Option<ByteCharge>>);

impl Delivered {
    /// Keep `charge` until the attempt ends.
    pub(super) fn keep(&self, charge: ByteCharge) {
        let mut held = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match held.as_mut() {
            Some(held) => held.merge(charge),
            None => *held = Some(charge),
        }
    }
}

/// `media` a remote tool returned, each image bounded as
/// [`Selection::read`] bounds an uncropped image within an equal share of
/// a `result_max_bytes` result, beside what bounding could not show.
///
/// An image of a format the reader does not decode passes unchanged, and
/// the tool result limit still refuses it when it is too large.
///
/// # Errors
/// Returns a `source_format` refusal for image data that is not base64 or
/// does not read as its MIME type, an `image_budget` refusal for one that
/// cannot shrink into its share, and a busy host stop when process memory
/// cannot hold its decoding now. Each bounded image's charge moves to
/// `delivered` with it.
pub(super) fn bound_images(
    media: Vec<MediaRef>,
    result_max_bytes: usize,
    limits: ExtractLimits,
    memory: &ByteLedger,
    delivered: &Delivered,
) -> Result<(Vec<MediaRef>, Vec<String>), ToolError> {
    let share = result_max_bytes / media.len().max(1);
    let mut limitations = Vec::new();
    let mut bounded = Vec::with_capacity(media.len());
    for item in media {
        let MediaSource::Base64 { mime_type, data } = &item.source else {
            bounded.push(item);
            continue;
        };
        let format = mime_type.parse::<MediaFormat>().ok().filter(|format| {
            matches!(
                format,
                MediaFormat::Png | MediaFormat::Jpeg | MediaFormat::Gif
            )
        });
        if format.is_none() {
            bounded.push(item);
            continue;
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|error| {
                refused(
                    "source_format",
                    "source",
                    format!("the image is not base64: {error}"),
                )
            })?;
        let selected = Selection {
            index: None,
            sha256: Sha256Hex::digest(&bytes),
            bytes: &bytes,
            format,
            result_max_bytes: share,
            limits,
            memory,
        }
        .image(ImageSelection::default())?;
        delivered.keep(selected.charge);
        limitations.extend(selected.limitations);
        bounded.extend(selected.media);
    }
    Ok((bounded, limitations))
}

/// Result room each text unit keeps for the `"reference"` field an exact
/// source's open attaches after selection: the key and a
/// `ref-<scope>-<index>` ID. It bounds the serialized result only; the ID's
/// process memory is charged as it is issued.
const REFERENCE_BYTES: usize = 64;

/// Where a text open continues: the exact source, next unit, and page size.
#[derive(Clone, Serialize, Deserialize)]
struct TextPosition {
    /// The source digest the cursor was issued for.
    sha256: Sha256Hex,
    /// The one-based unit the next page starts at.
    start: u32,
    /// Units per page.
    limit: u32,
}

/// Where a table open continues: the exact source, sheet, projection, page
/// size, and next source row.
#[derive(Clone, Serialize, Deserialize)]
struct TablePosition {
    /// The source digest the cursor was issued for.
    sha256: Sha256Hex,
    /// The XLSX sheet, or `None` for a CSV or the first sheet.
    sheet: Option<String>,
    /// Projected columns, or every column.
    columns: Option<Vec<String>>,
    /// Rows per page.
    limit: u32,
    /// The next source row, the header being row 1.
    row: u64,
}

/// A page size: [`DEFAULT_PAGE`] when absent, at least one, at most
/// [`MAX_PAGE`].
pub(super) fn page(limit: Option<u32>) -> u32 {
    limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE)
}

/// `position` as an opaque URL-safe cursor.
pub(super) fn encode_cursor<T: Serialize>(position: &T) -> String {
    let json = serde_json::to_vec(position).unwrap_or_default();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
}

/// The position opaque `cursor` encodes.
///
/// # Errors
/// Returns a `cursor` Validation refusal for a cursor this server did not
/// issue.
pub(super) fn decode_cursor<T: DeserializeOwned>(cursor: &str) -> Result<T, ToolError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .ok_or_else(|| {
            refused(
                "cursor",
                "cursor",
                "the cursor is not one this tool issued; pass a next_cursor unchanged".to_owned(),
            )
        })
}

/// The MIME type of image `format`.
const fn mime(format: MediaFormat) -> &'static str {
    match format {
        MediaFormat::Jpeg => "image/jpeg",
        _ => "image/png",
    }
}

/// The refusal of a `kind` selection of a file of `format`.
fn unsupported(kind: &str, format: Option<MediaFormat>) -> ToolError {
    let format = format.map_or_else(
        || "an unknown format".to_owned(),
        |format| format.to_string(),
    );
    refused(
        "selection_kind",
        "selection",
        format!(
            "a {kind} selection cannot read {format}; use a read kind artifacts.list_files reports"
        ),
    )
}

/// A bounded browser preview of `selection` of the stored Artifact file
/// `entry` at `object`, read by the same selection owner `artifacts.open`
/// uses, under the Deployment's input file and result limits.
///
/// The caller has already authorized the Card read and resolved `entry`
/// from the completed-object inventory. A file over the input file limit,
/// or a format or selection the reader cannot serve, answers no content and
/// says why in `limitations`; the original stays downloadable. Only a file
/// within the limit is read, and its bytes are checked against the stored
/// length and digest before any selection.
///
/// # Errors
/// Returns `WYRD_SERVER_503_SERVICE_UNAVAILABLE` when process memory cannot
/// hold the read now, the storage errors of the object read, and an
/// internal error when the stored row or bytes disagree with each other.
pub(crate) async fn preview(
    state: &crate::domain_state::VerificationState,
    object: &wyrd_storage::tenant_path::ValidatedPath,
    entry: &wyrd_spec::registry::StoredArtifactEntry,
    selection: ArtifactSelection,
) -> Result<CardFilePreview, WyrdError> {
    let limits = state
        .verification
        .blocks()
        .map_or_else(super::HostedLimits::default, |blocks| *blocks.limits());
    let sha256 = super::evidence::stored_digest(entry)
        .ok_or_else(|| WyrdError::internal("the stored file digest is malformed"))?;
    let size = u64::try_from(entry.size_bytes)
        .map_err(|_| WyrdError::internal("the stored file size is negative"))?;
    let format = super::evidence::stored_format(entry);
    let unread = |limitation: String| CardFilePreview {
        sha256,
        size_bytes: size,
        format,
        selection: None,
        content: None,
        media: None,
        next_cursor: None,
        limitations: vec![limitation],
    };
    if size > limits.file_max_bytes {
        return Ok(unread(format!(
            "the file is {size} bytes, over the {} byte preview limit; download the original",
            limits.file_max_bytes
        )));
    }
    let busy = || WyrdError::ServiceUnavailable {
        message: "process memory cannot hold the preview now; retry".to_owned(),
        details: json!({}),
    };
    let memory = state.resources.memory().clone();
    let charge = memory.try_charge(size).map_err(|_| busy())?;
    let bytes = state
        .storage
        .get_object_bounded(object, size)
        .await
        .map_err(|error| {
            WyrdError::from(wyrd_spec::error::storage::WyrdStorageError::from(error))
        })?;
    if u64::try_from(bytes.len()).ok() != Some(size) || Sha256Hex::digest(&bytes) != sha256 {
        return Err(WyrdError::internal(
            "the stored file does not match its recorded length and digest",
        ));
    }
    let selected = tokio::task::spawn_blocking(move || {
        let _source = charge;
        Selection {
            index: None,
            bytes: &bytes,
            sha256,
            format,
            result_max_bytes: limits.tool_result_max_bytes,
            limits: limits.extract(),
            memory: &memory,
        }
        .read(selection)
    })
    .await
    .map_err(|error| WyrdError::internal(format!("the preview read stopped: {error}")))?;
    match selected {
        Ok(selected) => Ok(CardFilePreview {
            sha256,
            size_bytes: size,
            format,
            selection: Some(selected.selection),
            content: Some(selected.content),
            media: selected.media.and_then(|media| match media.source {
                MediaSource::Base64 { mime_type, data } => Some(PreviewMedia { mime_type, data }),
                _ => None,
            }),
            next_cursor: selected.next_cursor,
            limitations: selected.limitations,
        }),
        Err(ToolError::StructuredInvocation(refusal)) if refusal.status < 500 => {
            Ok(unread(refusal.detail))
        }
        Err(_) => Err(busy()),
    }
}

/// The refusal of bytes that do not read as their format.
fn unreadable(error: ExtractError) -> ToolError {
    refused("source_format", "source", error.0)
}

/// A model-correctable Validation refusal under repair `rule` on `field`.
pub(super) fn refused(rule: &str, field: &str, message: String) -> ToolError {
    tool_error(&WyrdError::Validation {
        message,
        details: json!({"rule": rule, "field": field}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted::HostedLimits;

    /// A header and `rows` one-cell data rows.
    fn csv(rows: usize) -> Vec<u8> {
        let mut table = b"n\n".to_vec();
        for row in 0..rows {
            table.extend_from_slice(format!("{row}\n").as_bytes());
        }
        table
    }

    /// A selection of `bytes` read as `format` with default limits, charging
    /// `memory`.
    fn of<'a>(bytes: &'a [u8], format: MediaFormat, memory: &'a ByteLedger) -> Selection<'a> {
        Selection {
            index: None,
            bytes,
            sha256: Sha256Hex::digest(bytes),
            format: Some(format),
            result_max_bytes: HostedLimits::default().tool_result_max_bytes,
            limits: HostedLimits::default().extract(),
            memory,
        }
    }

    /// The repair rule of a Validation refusal.
    fn rule(error: &ToolError) -> String {
        let ToolError::StructuredInvocation(problem) = error else {
            panic!("not a refusal: {error:?}");
        };
        problem
            .safe_details
            .as_ref()
            .and_then(|details| details["rule"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    /// An issued cursor continues the exact rows after its page, while a
    /// cursor whose decoded limit or position was edited past the page
    /// ceiling is refused, so no continuation returns more than
    /// [`MAX_PAGE`] rows or text units.
    ///
    /// # Panics
    /// Panics when an edited cursor reads, or an issued one stops.
    #[test]
    fn cursors_cannot_widen_past_the_page_ceiling() {
        let memory = ByteLedger::new(u64::MAX);
        let table = csv(201);
        let source = of(&table, MediaFormat::Csv, &memory);
        let first = source
            .read(ArtifactSelection::Table(TableSelection {
                limit: Some(200),
                ..TableSelection::default()
            }))
            .expect("the first page reads");
        let OpenedContent::Table(page) = &first.content else {
            panic!("a table");
        };
        assert_eq!(page.rows.len(), 200);
        let cursor = first.next_cursor.expect("one row follows");
        let rest = source
            .read(ArtifactSelection::Table(TableSelection {
                cursor: Some(cursor.clone()),
                ..TableSelection::default()
            }))
            .expect("the issued cursor continues");
        let OpenedContent::Table(rest) = rest.content else {
            panic!("a table");
        };
        assert_eq!(
            rest.rows,
            [TableRow {
                row: 202,
                cells: vec!["200".to_owned()],
                reference: None,
            }]
        );

        let mut edited: TablePosition = decode_cursor(&cursor).expect("decodes");
        (edited.row, edited.limit) = (2, 201);
        let widened = source.read(ArtifactSelection::Table(TableSelection {
            cursor: Some(encode_cursor(&edited)),
            ..TableSelection::default()
        }));
        assert_eq!(
            widened.err().map(|error| rule(&error)).as_deref(),
            Some("table_cursor")
        );
        (edited.row, edited.limit) = (1, 200);
        let header = source.read(ArtifactSelection::Table(TableSelection {
            cursor: Some(encode_cursor(&edited)),
            ..TableSelection::default()
        }));
        assert_eq!(
            header.err().map(|error| rule(&error)).as_deref(),
            Some("table_cursor")
        );

        let text = of(&table, MediaFormat::Text, &memory);
        let widened = text.read(ArtifactSelection::Text(TextSelection {
            cursor: Some(encode_cursor(&TextPosition {
                sha256: text.sha256,
                start: 1,
                limit: 201,
            })),
            ..TextSelection::default()
        }));
        assert_eq!(
            widened.err().map(|error| rule(&error)).as_deref(),
            Some("text_cursor")
        );
    }

    /// A selection charges process memory for its working buffers before
    /// it allocates them, keeps a charge for the content it returns for as
    /// long as that content lives, and returns everything else when it
    /// ends, whether it reads or is refused; a ledger that cannot hold the
    /// buffers stops the call busy with no content, and a PDF is refused
    /// before its bytes are copied and parsed. A small document needs
    /// only its actual extraction beside the result buffer.
    ///
    /// # Panics
    /// Panics when a read runs uncharged, returned content is held
    /// uncharged, a charge outlives its content, a cramped ledger is not
    /// busy, or a PDF parses before it is admitted.
    #[test]
    fn selections_charge_working_memory_and_returned_content() {
        /// A complete one-pixel PNG.
        const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let png = base64::engine::general_purpose::STANDARD
            .decode(PIXEL)
            .expect("base64");
        let crop = || {
            ArtifactSelection::Image(ImageSelection {
                crop: Some(wyrd_spec::registry::Crop {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                }),
                page: None,
            })
        };
        let busy = |result: Result<Selected, ToolError>| match result {
            Err(ToolError::Invocation { cause, .. }) => assert!(
                cause
                    .as_ref()
                    .and_then(|cause| cause.downcast_ref::<BlockError>())
                    .is_some_and(|cause| matches!(cause, BlockError::Busy { .. })),
                "{cause:?}"
            ),
            Err(other) => panic!("not busy: {other:?}"),
            Ok(_) => panic!("a cramped ledger read"),
        };
        let result_max = HostedLimits::default().tool_result_max_bytes as u64;

        let cramped = ByteLedger::new(2 * result_max);
        busy(of(&png, MediaFormat::Png, &cramped).read(crop()));
        busy(of(&csv(3), MediaFormat::Xlsx, &cramped).read(ArtifactSelection::Auto));
        // Bytes that do not parse as a PDF are refused as unreadable once
        // parsed, so a busy stop shows the copy was refused first.
        let pdf = [
            b"%PDF-1.4 ".as_slice(),
            &vec![b' '; HostedLimits::default().tool_result_max_bytes],
        ]
        .concat();
        busy(of(&pdf, MediaFormat::Pdf, &ByteLedger::new(pdf.len() as u64)).read(crop()));
        assert_eq!(cramped.used(), 0, "a refused read holds nothing");

        let expanded = serde_json::to_vec(&serde_json::json!({("k".repeat(1024)): vec![7;512]}))
            .expect("JSON fixture");
        let projecting = ByteLedger::new(result_max + (128 << 10));
        busy(of(&expanded, MediaFormat::Json, &projecting).read(ArtifactSelection::Auto));
        assert_eq!(projecting.used(), 0, "refused pointers are released");

        let document = br#"["policy"]"#;
        busy(
            of(document, MediaFormat::Json, &ByteLedger::new(result_max))
                .read(ArtifactSelection::Auto),
        );
        let selected = of(document, MediaFormat::Json, &cramped)
            .read(ArtifactSelection::Auto)
            .expect("a small document fits below the extraction ceiling");
        let OpenedContent::Text(text) = &selected.content else {
            panic!("expected document text");
        };
        assert_eq!(text.units[0].text, "policy");
        assert_eq!(cramped.used(), selected.charge.bytes());
        drop(selected);
        assert_eq!(cramped.used(), 0);

        let roomy = ByteLedger::new(u64::MAX);
        for (bytes, format, selection) in [
            (png.clone(), MediaFormat::Png, crop()),
            (png.clone(), MediaFormat::Png, ArtifactSelection::Auto),
            (csv(3), MediaFormat::Csv, ArtifactSelection::Auto),
            (
                csv(3),
                MediaFormat::Csv,
                ArtifactSelection::Text(TextSelection::default()),
            ),
        ] {
            let read = of(&bytes, format, &roomy)
                .read(selection)
                .expect("the selection reads");
            let held = match (&read.media, &read.content) {
                (Some(media), _) => match &media.source {
                    MediaSource::Base64 { data, .. } => data.len(),
                    other => panic!("not inline media: {other:?}"),
                },
                (None, OpenedContent::Table(table)) => table
                    .rows
                    .iter()
                    .flat_map(|row| &row.cells)
                    .chain(&table.columns)
                    .map(String::len)
                    .sum(),
                (None, OpenedContent::Text(text)) => {
                    text.units.iter().map(|unit| unit.text.len()).sum()
                }
                (None, OpenedContent::Image(_)) => panic!("an image without media"),
            } as u64;
            assert!(held > 0, "{format} returned content");
            assert!(
                roomy.used() >= held,
                "{format}: {} bytes charged while {held} are returned",
                roomy.used()
            );
            assert_eq!(
                roomy.used(),
                read.charge.bytes(),
                "only the content's charge stays"
            );
            let delivered = Delivered::default();
            delivered.keep(read.charge);
            assert!(roomy.used() >= held, "the charge moves with the content");
            drop(delivered);
            assert_eq!(
                roomy.used(),
                0,
                "the charge returns once the content is released"
            );
        }
        let refused =
            of(&png, MediaFormat::Png, &roomy).read(ArtifactSelection::Image(ImageSelection {
                crop: None,
                page: Some(2),
            }));
        assert_eq!(
            refused.err().map(|error| rule(&error)).as_deref(),
            Some("image_page")
        );
        assert_eq!(roomy.used(), 0, "a refused selection returns its charge");
    }
}
