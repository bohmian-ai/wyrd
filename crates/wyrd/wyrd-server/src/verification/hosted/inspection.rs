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
use vala_verify::blocks::tool_error;
use wyrd_loader::{ExtractError, ExtractLimits, Extraction, Image, TableSlice, units};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::error::WyrdError;
use wyrd_spec::registry::{
    ArtifactSelection, DEFAULT_PAGE, ImageSelection, MAX_PAGE, OpenedContent, OpenedImage,
    OpenedTable, OpenedText, ReadKind, TableRow, TableSelection, TextSelection, TextUnit,
};
use wyrd_spec::verification::execution::Locator;

/// Most pixels an image is decoded with: 16 megapixels, 64 MiB as RGBA.
// ponytail: decoded pixels are not charged to the memory ledger; charge
// them when concurrent large opens measurably pressure process memory.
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
}

/// One requested selection of a source whose bytes and digest are known.
pub(super) struct Selection<'a> {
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
}

impl Selection<'_> {
    /// Read `selection` of the source.
    ///
    /// # Errors
    /// Returns a Validation refusal for a selection the format cannot
    /// serve, a crop outside the image, a missing page, sheet, or column, a
    /// cursor issued for another source, a text unit larger than the result
    /// limit, or bytes that do not read as the format.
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

    /// Pixels of an image: the original bytes when uncropped and within the
    /// media budget, otherwise the decoded region re-encoded as PNG and
    /// shrunk by the smallest whole factor that fits.
    ///
    /// # Errors
    /// See [`Self::read`].
    fn image(&self, selection: ImageSelection) -> Result<Selected, ToolError> {
        let format = match self.format {
            Some(format @ (MediaFormat::Png | MediaFormat::Jpeg | MediaFormat::Gif)) => format,
            other => return Err(unsupported("image", other)),
        };
        let budget = self.result_max_bytes.saturating_sub(RESULT_ENVELOPE_BYTES) / 4 * 3;
        let mut limitations = Vec::new();
        let page = selection.page.unwrap_or(1);
        let (encoded, width, height, mime) = if selection.crop.is_none()
            && page == 1
            && format != MediaFormat::Gif
            && self.bytes.len() <= budget
        {
            let (width, height) = Image::dimensions(self.bytes, format).map_err(unreadable)?;
            (self.bytes.to_vec(), width, height, mime(format))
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
                encoded,
                region.width.div_ceil(factor),
                region.height.div_ceil(factor),
                "image/png",
            )
        };
        Ok(Selected {
            selection: ArtifactSelection::Image(selection),
            content: OpenedContent::Image(OpenedImage {
                width,
                height,
                mime_type: mime.to_owned(),
            }),
            media: Some(MediaRef {
                kind: MediaKind::Image,
                source: MediaSource::Base64 {
                    mime_type: mime.to_owned(),
                    data: base64::engine::general_purpose::STANDARD.encode(encoded),
                },
            }),
            next_cursor: None,
            limitations,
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
        Ok(Selected {
            selection: ArtifactSelection::Table(selection),
            content: OpenedContent::Table(OpenedTable {
                columns: slice.columns,
                rows: slice
                    .rows
                    .into_iter()
                    .map(|(row, cells)| TableRow { row, cells })
                    .collect(),
            }),
            media: None,
            next_cursor,
            limitations: Vec::new(),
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
            let unit = self
                .extracted(format)?
                .into_iter()
                .find(|(locator, _)| *locator == wanted)
                .ok_or_else(|| {
                    refused(
                        "text_selection",
                        "selection",
                        format!("the document has no page {number}"),
                    )
                })?;
            (vec![unit], false)
        } else {
            let skip = position.start as usize - 1;
            let take = position.limit as usize;
            if matches!(
                format,
                MediaFormat::Text | MediaFormat::Markdown | MediaFormat::Csv | MediaFormat::Html
            ) {
                let text = std::str::from_utf8(self.bytes).map_err(|error| {
                    refused(
                        "source_format",
                        "source",
                        format!("the file is not UTF-8: {error}"),
                    )
                })?;
                let mut lines = (1_u32..).zip(text.lines()).skip(skip);
                let found = lines
                    .by_ref()
                    .take(take)
                    .map(|(number, line)| {
                        let at = Locator::Lines {
                            start: number,
                            end: number,
                        };
                        (at, line.to_owned())
                    })
                    .collect();
                (found, lines.next().is_some())
            } else {
                let mut all = self.extracted(format)?.into_iter().skip(skip);
                let found = all.by_ref().take(take).collect();
                (found, all.next().is_some())
            }
        };
        let budget = self.result_max_bytes.saturating_sub(RESULT_ENVELOPE_BYTES);
        let (mut spent, mut stopped) = (0_usize, false);
        let mut kept = Vec::with_capacity(found.len());
        for (locator, text) in found {
            let unit = TextUnit { locator, text };
            let size = serde_json::to_vec(&unit).map_or(usize::MAX, |json| json.len());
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
        Ok(Selected {
            selection: ArtifactSelection::Text(selection),
            content: OpenedContent::Text(OpenedText { units: kept }),
            media: None,
            next_cursor,
            limitations: Vec::new(),
        })
    }

    /// The located units the extractor reads from a document or workbook.
    ///
    /// # Errors
    /// Returns a `source_format` refusal for bytes the extractor refuses.
    fn extracted(&self, format: MediaFormat) -> Result<Vec<(Locator, String)>, ToolError> {
        let output = Extraction::new(&self.limits)
            .run(self.bytes, format)
            .map_err(unreadable)?;
        Ok(units(&output, self.bytes))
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
/// does not read as its MIME type, and an `image_budget` refusal for one
/// that cannot shrink into its share.
pub(super) fn bound_images(
    media: Vec<MediaRef>,
    result_max_bytes: usize,
    limits: ExtractLimits,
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
            sha256: Sha256Hex::digest(&bytes),
            bytes: &bytes,
            format,
            result_max_bytes: share,
            limits,
        }
        .image(ImageSelection::default())?;
        limitations.extend(selected.limitations);
        bounded.extend(selected.media);
    }
    Ok((bounded, limitations))
}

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
