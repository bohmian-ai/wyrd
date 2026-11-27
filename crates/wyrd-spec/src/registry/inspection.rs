//! Artifact inspection wire contracts: `artifacts.list_files`,
//! `artifacts.download`, and `artifacts.open`.
//!
//! Listing projects an exact Artifact's stored inventory without reading a
//! byte; downloading transfers one verified original into an invocation's
//! `/work`; opening returns a bounded, model-visible selection of one
//! source with the identity, digest, and locations it consumed. The three are
//! distinct operations with distinct budgets: a full download may be refused
//! while a bounded open of the same file succeeds.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skald_spec::MediaFormat;

use crate::auth::Sha256Hex;
use crate::ids::CardUid;
use crate::reference::CardRef;
use crate::verification::execution::Locator;

/// Entries an inventory page or table selection returns when the caller
/// names no limit.
pub const DEFAULT_PAGE: u32 = 50;

/// Most entries an inventory page or table selection returns, whatever the
/// caller asks; byte, memory, and media ceilings may return fewer.
pub const MAX_PAGE: u32 = 200;

/// `artifacts.list_files`: one page of an exact Artifact's stored files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ListArtifactFilesRequest {
    /// Exact Artifact Card reference.
    pub card: CardRef,
    /// Keep only paths starting with this prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// `next_cursor` of the previous page of this same listing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Most files to return; [`DEFAULT_PAGE`] when absent, at most
    /// [`MAX_PAGE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// One page of stored files, in path order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ListArtifactFilesResponse {
    /// The page's files.
    pub files: Vec<ArtifactFile>,
    /// Continues this listing, or `null` after its last file.
    pub next_cursor: Option<String>,
}

/// One stored Artifact file as its inventory records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ArtifactFile {
    /// Card-relative path.
    pub path: String,
    /// Stored length in bytes.
    pub size_bytes: u64,
    /// SHA-256 of the stored bytes.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub sha256: Sha256Hex,
    /// The format its stored content type or extension names, if supported.
    #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
    pub format: Option<MediaFormat>,
    /// The selections `artifacts.open` reads it with; empty when none.
    pub read_kinds: Vec<ReadKind>,
}

/// A selection kind `artifacts.open` supports for a format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReadKind {
    /// Bounded pixels.
    Image,
    /// Ordered cells.
    Table,
    /// Bounded text.
    Text,
}

impl ReadKind {
    /// The selections that read `format`, in preference order; none for an
    /// unknown or unsupported one.
    #[must_use]
    pub fn of(format: Option<MediaFormat>) -> Vec<Self> {
        match format {
            Some(MediaFormat::Png | MediaFormat::Jpeg | MediaFormat::Gif | MediaFormat::Tiff) => {
                vec![Self::Image]
            }
            Some(MediaFormat::Csv | MediaFormat::Xlsx) => vec![Self::Table, Self::Text],
            Some(MediaFormat::Pdf) => vec![Self::Text, Self::Image],
            Some(
                MediaFormat::Text
                | MediaFormat::Markdown
                | MediaFormat::Json
                | MediaFormat::Html
                | MediaFormat::Docx
                | MediaFormat::Pptx,
            ) => vec![Self::Text],
            _ => Vec::new(),
        }
    }
}

/// One file of an exact Artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ArtifactFileRef {
    /// Exact Artifact Card reference; results carry its UID.
    pub card: CardRef,
    /// Card-relative file path.
    pub path: String,
}

/// `artifacts.download`: copy one exact Artifact file into the invocation's
/// `/work`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DownloadArtifactRequest {
    /// Exact Artifact Card reference.
    pub card: CardRef,
    /// Card-relative file path.
    pub path: String,
    /// New file path under `/work`; an existing path is refused.
    pub destination: String,
}

/// A verified original placed in `/work` by `artifacts.download`.
///
/// The copy is staged, checked against the stored size and digest, then
/// renamed into place, so `path` either holds exactly `sha256` or does not
/// exist. An `artifacts.open` of `path` reports this original only while the
/// file still holds those bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DownloadedArtifact {
    /// The `/work` path written.
    pub path: String,
    /// Exact Artifact Card the bytes came from, with its UID.
    pub card: CardRef,
    /// Card-relative path of the original.
    pub artifact_path: String,
    /// Bytes written.
    pub size_bytes: u64,
    /// SHA-256 of the bytes written, equal to the stored digest.
    pub sha256: Sha256Hex,
}

/// What `artifacts.open` reads: exactly one source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ArtifactSource {
    /// A stored file of an exact Artifact.
    Artifact(ArtifactFileRef),
    /// A file visible in the invocation's own workspace.
    Workspace {
        /// Absolute `/inputs` or `/work` path.
        path: String,
    },
    /// A file a registered MCP server returned to this step attempt.
    External {
        /// The [`ExternalFile::handle`] the server's tool result carried.
        handle: String,
    },
}

/// A file a registered MCP server's tool returned as embedded resource
/// content, admitted for the receiving Agent step attempt.
///
/// The handle is opaque and random. It names the file only inside the step
/// attempt whose tool call received it: another attempt, invocation, or
/// tenant resolves it to nothing. The bytes stay as the server sent them,
/// held in managed memory until the attempt ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExternalFile {
    /// What `artifacts.open` reads the file by, as an `external` source.
    pub handle: String,
    /// The exact Mcp Card whose server returned the file.
    pub mcp: CardRef,
    /// The server tool whose result carried the file.
    pub tool: String,
    /// The resource URI the server gave.
    pub uri: String,
    /// The MIME type the server declared, when it declared one.
    pub mime_type: Option<String>,
    /// SHA-256 of the bytes the server returned.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub sha256: Sha256Hex,
    /// Length of those bytes.
    pub size_bytes: u64,
}

/// `artifacts.open`: one source and one selection of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OpenArtifactRequest {
    /// What to read.
    pub source: ArtifactSource,
    /// What part of it to read.
    pub selection: ArtifactSelection,
}

/// Which part of a source `artifacts.open` reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ArtifactSelection {
    /// Bounded pixels of an image.
    Image(ImageSelection),
    /// Ordered cells of a table.
    Table(TableSelection),
    /// Located units of text.
    Text(TextSelection),
    /// The default selection of the file's first [`ReadKind`]; a result
    /// echoes the selection it resolved to.
    Auto,
}

/// An image selection; an empty one is the whole first page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ImageSelection {
    /// Pixel region of the source image; `null` is the whole image.
    #[serde(default)]
    pub crop: Option<Crop>,
    /// One-based page: a GIF's frame, a TIFF's image, or a PDF page,
    /// rendered; page 1 when absent, the only page of a PNG or JPEG.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
}

/// A pixel rectangle, origin top-left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Crop {
    /// Left column.
    pub x: u32,
    /// Top row.
    pub y: u32,
    /// Width in pixels, at least one.
    pub width: u32,
    /// Height in pixels, at least one.
    pub height: u32,
}

/// A table selection: projected columns and a bounded run of data rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TableSelection {
    /// The XLSX sheet to read; the first sheet when absent. A CSV has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    /// Header names to project, in the order returned; every column when
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<String>>,
    /// `next_cursor` of a previous open of this same source and selection;
    /// it carries the projection and limit, so neither is repeated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Most data rows; [`DEFAULT_PAGE`] when absent, at most [`MAX_PAGE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// A text selection: one page or slide of a document, or a run of its
/// located units; an empty one is the first [`DEFAULT_PAGE`] units.
///
/// Units are what citations locate: PDF pages and PPTX slides, DOCX and
/// XLSX text fields by JSON pointer, and the lines of every other text
/// format, HTML included as its source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TextSelection {
    /// The one PDF page or PPTX slide to read; it cannot combine with
    /// `start`, `limit`, or `cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    /// One-based first unit; 1 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<u32>,
    /// Most units; [`DEFAULT_PAGE`] when absent, at most [`MAX_PAGE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// `next_cursor` of a previous text open of this same source; it
    /// carries the position and limit, so neither is repeated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// What `artifacts.open` read and returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OpenArtifactResult {
    /// The source as requested.
    pub source: ArtifactSource,
    /// The exact Artifact file the bytes are, when known: the source itself,
    /// or the original a workspace file still holds unchanged.
    pub original: Option<ArtifactFileRef>,
    /// The registered server, tool, and resource an `external` source came
    /// from; `null` for every other source.
    pub external: Option<ExternalFile>,
    /// SHA-256 of the whole source file.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub sha256: Sha256Hex,
    /// Length of the whole source file in bytes.
    pub size_bytes: u64,
    /// The format the file was read as.
    #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
    pub format: Option<MediaFormat>,
    /// The selection actually read.
    pub selection: ArtifactSelection,
    /// The content read; an image's pixels travel beside this result as
    /// native model media.
    pub content: OpenedContent,
    /// Continues this selection, or `null` when nothing follows.
    pub next_cursor: Option<String>,
    /// What the read could not show, such as a downscaled image.
    pub limitations: Vec<String>,
}

/// The content of one open.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum OpenedContent {
    /// The delivered image's dimensions; its pixels are the media.
    Image(OpenedImage),
    /// Ordered cells.
    Table(OpenedTable),
    /// Located text.
    Text(OpenedText),
}

/// Located units of text, each whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OpenedText {
    /// The units read, in source order.
    pub units: Vec<TextUnit>,
}

/// One located unit of text, as a citation names it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TextUnit {
    /// Where the unit is in the source.
    pub locator: Locator,
    /// The unit's text.
    pub text: String,
    /// The evidence reference a Verdict cites this unit by, issued when the
    /// source is an exact Artifact original; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

/// The image delivered to the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OpenedImage {
    /// Delivered width in pixels.
    pub width: u32,
    /// Delivered height in pixels.
    pub height: u32,
    /// MIME type of the delivered media.
    pub mime_type: String,
    /// The evidence reference a Verdict cites the selected page or crop by,
    /// issued when the source is an exact Artifact original; absent
    /// otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

/// Ordered cells of a bounded run of data rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OpenedTable {
    /// Projected header names, in cell order.
    pub columns: Vec<String>,
    /// The rows read.
    pub rows: Vec<TableRow>,
}

/// One source row's projected cells.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TableRow {
    /// One-based source row number; the header is row 1.
    pub row: u64,
    /// Cell text in [`OpenedTable::columns`] order.
    pub cells: Vec<String>,
    /// The evidence reference a Verdict cites this row by, issued when the
    /// source is an exact Artifact original; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

/// One bounded browser preview of an exact Artifact file: the file, by its
/// Card version and path inside it, and the part of it to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CardFilePreviewRequest {
    /// The Artifact Card version holding the file.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub card_uid: CardUid,
    /// The file's path inside the Artifact.
    pub relative_path: String,
    /// What part of the file to read.
    pub selection: ArtifactSelection,
}

/// What a browser preview of one Artifact file read, or why it read
/// nothing: `content` is `null` when the file is over the preview limit or
/// its format or the selection cannot be read, and `limitations` says why.
/// The original stays downloadable either way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CardFilePreview {
    /// SHA-256 of the whole original file.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub sha256: Sha256Hex,
    /// Length of the whole original file in bytes.
    pub size_bytes: u64,
    /// The format the file was read as, when known.
    #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
    pub format: Option<MediaFormat>,
    /// The selection actually read, when one was.
    pub selection: Option<ArtifactSelection>,
    /// The content read.
    pub content: Option<OpenedContent>,
    /// An image selection's delivered pixels.
    pub media: Option<PreviewMedia>,
    /// Continues this selection, or `null` when nothing follows.
    pub next_cursor: Option<String>,
    /// What the read could not show, or why it read nothing.
    pub limitations: Vec<String>,
}

/// Delivered image bytes of one preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PreviewMedia {
    /// MIME type of `data`.
    pub mime_type: String,
    /// Standard base64 of the image bytes.
    pub data: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Sources and selections are single-key tagged objects, so a request
    /// can never mix two sources.
    ///
    /// # Panics
    /// Panics when the wire forms change or a mixed source is accepted.
    #[test]
    fn open_requests_take_exactly_one_source_and_selection() {
        let request: OpenArtifactRequest = serde_json::from_value(json!({
            "source": {"workspace": {"path": "/inputs/a.png"}},
            "selection": {"image": {"crop": {"x": 1, "y": 0, "width": 2, "height": 2}}},
        }))
        .expect("a workspace image request parses");
        assert_eq!(
            request.selection,
            ArtifactSelection::Image(ImageSelection {
                crop: Some(Crop {
                    x: 1,
                    y: 0,
                    width: 2,
                    height: 2
                }),
                page: None,
            })
        );
        assert!(
            serde_json::from_value::<ArtifactSource>(json!({
                "workspace": {"path": "/inputs/a.png"},
                "artifact": {"card": {"kind": "Artifact", "name": "a", "version": "1.0.0"}, "path": "a.png"},
            }))
            .is_err()
        );
        assert_eq!(
            serde_json::to_value(ArtifactSelection::Image(ImageSelection::default()))
                .expect("serializes"),
            json!({"image": {"crop": null}})
        );
        assert_eq!(
            serde_json::from_value::<ArtifactSelection>(json!("auto")).expect("auto parses"),
            ArtifactSelection::Auto
        );
        assert_eq!(
            serde_json::from_value::<ArtifactSelection>(json!({"text": {"start": 2, "limit": 1}}))
                .expect("a text range parses"),
            ArtifactSelection::Text(TextSelection {
                start: Some(2),
                limit: Some(1),
                ..TextSelection::default()
            })
        );
    }
}
