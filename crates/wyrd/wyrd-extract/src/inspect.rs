//! Bounded selections of one file: an image's pixels and a table's cells.
//!
//! `artifacts.open` reads a selection, never a whole document: [`Image`]
//! decodes a PNG, JPEG, one GIF frame, one TIFF page, or one rendered PDF
//! page under a pixel ceiling, crops it, and shrinks it to fit a media
//! budget, and [`TableSlice`] streams CSV
//! records or one XLSX sheet's cells, keeping only the projected cells of a
//! bounded run of rows. Both are pure and synchronous; the caller owns the
//! bytes, their identity, and the budgets.

use std::io::Cursor;

use calamine::{Data, Reader as _, Xlsx};
use wyrd_spec::MediaFormat;
use wyrd_spec::verification::execution::Locator;

use crate::extract::{ExtractError, ExtractLimits, zip_guard};

/// Decoded 8-bit pixels: RGB, or RGBA when the source has alpha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bytes per pixel: 3 or 4.
    channels: usize,
    /// Row-major pixels, `width * height * channels` bytes.
    pixels: Vec<u8>,
}

impl Image {
    /// How many pages `bytes` of raster image `format` holds, the pages
    /// [`Self::decode`] serves and a citation may name: a GIF's frames, a
    /// TIFF's images, and the one page of a PNG or JPEG. Frame data is
    /// skipped, never decoded.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a format that is not a raster image or
    /// bytes that do not parse as the format.
    pub fn pages(bytes: &[u8], format: MediaFormat) -> Result<u32, ExtractError> {
        match format {
            MediaFormat::Png | MediaFormat::Jpeg => Ok(1),
            MediaFormat::Gif => {
                let mut decoder = gif::DecodeOptions::new()
                    .read_info(bytes)
                    .map_err(|error| unreadable(format, &error))?;
                let mut frames = 0_u32;
                while decoder
                    .next_frame_info()
                    .map_err(|error| unreadable(format, &error))?
                    .is_some()
                {
                    frames += 1;
                }
                Ok(frames)
            }
            MediaFormat::Tiff => {
                let mut decoder = tiff::decoder::Decoder::new(Cursor::new(bytes))
                    .map_err(|error| unreadable(format, &error))?;
                let mut images = 1_u32;
                while decoder.more_images() {
                    decoder
                        .next_image()
                        .map_err(|error| unreadable(format, &error))?;
                    images += 1;
                }
                Ok(images)
            }
            other => Err(ExtractError(format!(
                "{other} is not a raster image format"
            ))),
        }
    }

    /// The width and height one-based page `page` of `bytes` of `format`
    /// decodes to: a PNG's, JPEG's, or GIF's header size, a TIFF page's
    /// declared size, or a PDF page's size rendered at [`PDF_SCALE`].
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a format that is not an image or PDF,
    /// a TIFF or PDF page the file lacks, or bytes whose header does not
    /// parse as the format.
    pub fn dimensions(
        bytes: &[u8],
        format: MediaFormat,
        page: u32,
    ) -> Result<(u32, u32), ExtractError> {
        match format {
            MediaFormat::Pdf => {
                let pdf = Self::pdf(bytes)?;
                let (width, height) = Self::pdf_page(&pdf, page)?.render_dimensions();
                Ok(scaled(width, height, PDF_SCALE))
            }
            MediaFormat::Tiff => Self::tiff_page(bytes, page)?
                .dimensions()
                .map_err(|error| unreadable(format, &error)),
            MediaFormat::Gif => {
                let decoder = gif::DecodeOptions::new()
                    .read_info(bytes)
                    .map_err(|error| unreadable(format, &error))?;
                Ok((u32::from(decoder.width()), u32::from(decoder.height())))
            }
            MediaFormat::Png => {
                let reader = png::Decoder::new(Cursor::new(bytes))
                    .read_info()
                    .map_err(|error| unreadable(format, &error))?;
                let info = reader.info();
                Ok((info.width, info.height))
            }
            MediaFormat::Jpeg => {
                let mut decoder = jpeg_decoder::Decoder::new(bytes);
                decoder
                    .read_info()
                    .map_err(|error| unreadable(format, &error))?;
                let info = decoder
                    .info()
                    .ok_or_else(|| ExtractError("the JPEG declares no frame".to_owned()))?;
                Ok((u32::from(info.width), u32::from(info.height)))
            }
            other => Err(ExtractError(format!("{other} is not an image format"))),
        }
    }

    /// Decode one-based page `page` of `bytes` of `format`, refusing before
    /// any pixel is decoded an image of more than `max_pixels` pixels.
    ///
    /// A PNG or JPEG has the one page; a GIF's pages are its frames, each
    /// shown as it appears once the frames before it are drawn; a TIFF's
    /// are its images; a PDF page is rendered on white at [`PDF_SCALE`],
    /// or the largest smaller scale that keeps it within `max_pixels`.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a non-image format, an image over the
    /// ceiling, a page the image lacks, or bytes that do not decode.
    pub fn decode(
        bytes: &[u8],
        format: MediaFormat,
        page: u32,
        max_pixels: u64,
    ) -> Result<Self, ExtractError> {
        if format == MediaFormat::Pdf {
            return Self::pdf_render(bytes, page, max_pixels);
        }
        let (width, height) = Self::dimensions(bytes, format, page)?;
        if u64::from(width) * u64::from(height) > max_pixels {
            return Err(ExtractError(format!(
                "the image is {width} x {height}, more than the {max_pixels}-pixel decode limit"
            )));
        }
        if format == MediaFormat::Gif {
            return Self::gif_frame(bytes, width, height, page);
        }
        if format == MediaFormat::Tiff {
            return Self::tiff_decode(bytes, width, height, page);
        }
        if page != 1 {
            return Err(ExtractError(format!("a {format} image has only page 1")));
        }
        let (channels, raw) = if format == MediaFormat::Png {
            let mut decoder = png::Decoder::new(Cursor::new(bytes));
            decoder.set_transformations(png::Transformations::normalize_to_color8());
            let mut reader = decoder
                .read_info()
                .map_err(|error| unreadable(format, &error))?;
            let mut buffer = vec![0; reader.output_buffer_size().unwrap_or(0)];
            let frame = reader
                .next_frame(&mut buffer)
                .map_err(|error| unreadable(format, &error))?;
            buffer.truncate(frame.buffer_size());
            let channels = match frame.color_type {
                png::ColorType::Grayscale => 1,
                png::ColorType::GrayscaleAlpha => 2,
                png::ColorType::Rgb => 3,
                _ => 4,
            };
            (channels, buffer)
        } else {
            let mut decoder = jpeg_decoder::Decoder::new(bytes);
            let raw = decoder
                .decode()
                .map_err(|error| unreadable(format, &error))?;
            let channels = match decoder.info().map(|info| info.pixel_format) {
                Some(jpeg_decoder::PixelFormat::L8) => 1,
                Some(jpeg_decoder::PixelFormat::RGB24) => 3,
                _ => {
                    return Err(ExtractError(
                        "only grayscale and RGB JPEG images can be opened".to_owned(),
                    ));
                }
            };
            (channels, raw)
        };
        Ok(Self::from_channels(width, height, channels, raw))
    }

    /// `raw` 8-bit samples of `channels` per pixel (gray, gray with alpha,
    /// RGB, or RGBA) as RGB, or RGBA when they carry alpha.
    fn from_channels(width: u32, height: u32, channels: usize, raw: Vec<u8>) -> Self {
        let pixels = match channels {
            1 => raw.iter().flat_map(|&gray| [gray, gray, gray]).collect(),
            2 => raw
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|&[gray, alpha]| [gray, gray, gray, alpha])
                .collect(),
            _ => raw,
        };
        Self {
            width,
            height,
            channels: if matches!(channels, 2 | 4) { 4 } else { 3 },
            pixels,
        }
    }

    /// GIF frame `page` of a `width` x `height` canvas as a viewer shows
    /// it: every frame up to it drawn in order, transparent pixels leaving
    /// what lies beneath, and each earlier frame disposed of as it declares
    /// before the next is drawn (its area cleared to transparent, or the
    /// canvas restored to what preceded it); RGB when the result is opaque
    /// throughout.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a page past the last frame or bytes that
    /// do not decode.
    fn gif_frame(bytes: &[u8], width: u32, height: u32, page: u32) -> Result<Self, ExtractError> {
        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let mut decoder = options
            .read_info(bytes)
            .map_err(|error| unreadable(MediaFormat::Gif, &error))?;
        let (columns, rows) = (width as usize, height as usize);
        let mut canvas = vec![0_u8; columns * rows * 4];
        // How the previous frame leaves the canvas before the next is drawn.
        let mut disposal: Option<(gif::DisposalMethod, [usize; 4], Option<Vec<u8>>)> = None;
        for drawn in 1..=page {
            let frame = decoder
                .read_next_frame()
                .map_err(|error| unreadable(MediaFormat::Gif, &error))?
                .ok_or_else(|| {
                    ExtractError(format!("the GIF has {} frames, not {page}", drawn - 1))
                })?;
            match disposal.take() {
                Some((gif::DisposalMethod::Background, [left, top, wide, high], _)) => {
                    for y in top..(top + high).min(rows) {
                        let row = y * columns;
                        let (start, end) = (left.min(columns), (left + wide).min(columns));
                        canvas[(row + start) * 4..(row + end) * 4].fill(0);
                    }
                }
                Some((gif::DisposalMethod::Previous, _, Some(before))) => canvas = before,
                _ => {}
            }
            let (left, top) = (usize::from(frame.left), usize::from(frame.top));
            let frame_width = usize::from(frame.width);
            let area = [left, top, frame_width, usize::from(frame.height)];
            let before = (frame.dispose == gif::DisposalMethod::Previous).then(|| canvas.clone());
            disposal = Some((frame.dispose, area, before));
            for (index, pixel) in frame.buffer.as_chunks::<4>().0.iter().enumerate() {
                let (x, y) = (left + index % frame_width, top + index / frame_width);
                if pixel[3] != 0 && x < columns && y < rows {
                    let at = (y * columns + x) * 4;
                    canvas[at..at + 4].copy_from_slice(pixel);
                }
            }
        }
        let opaque = canvas
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == u8::MAX);
        let (channels, pixels) = if opaque {
            let rgb = canvas
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[red, green, blue, _]| [red, green, blue])
                .collect();
            (3, rgb)
        } else {
            (4, canvas)
        };
        Ok(Self {
            width,
            height,
            channels,
            pixels,
        })
    }

    /// `bytes` parsed as a PDF.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for bytes that do not parse as one, an
    /// encrypted PDF included.
    fn pdf(bytes: &[u8]) -> Result<hayro::hayro_syntax::Pdf, ExtractError> {
        hayro::hayro_syntax::Pdf::new(bytes.to_vec())
            .map_err(|error| unreadable(MediaFormat::Pdf, &format!("{error:?}")))
    }

    /// One-based page `page` of `pdf`.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a page the PDF lacks.
    fn pdf_page(
        pdf: &hayro::hayro_syntax::Pdf,
        page: u32,
    ) -> Result<&hayro::hayro_syntax::page::Page<'_>, ExtractError> {
        let pages = pdf.pages();
        (page as usize)
            .checked_sub(1)
            .and_then(|index| pages.get(index))
            .ok_or_else(|| ExtractError(format!("the PDF has {} pages, not {page}", pages.len())))
    }

    /// PDF page `page` rendered on white at [`PDF_SCALE`], or at the scale
    /// that keeps it within `max_pixels`, as RGB.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for bytes that do not parse as a PDF, a page
    /// the PDF lacks, or a page too large to render at any scale above
    /// [`PDF_MIN_SCALE`] within `max_pixels`.
    fn pdf_render(bytes: &[u8], page: u32, max_pixels: u64) -> Result<Self, ExtractError> {
        let pdf = Self::pdf(bytes)?;
        let page = Self::pdf_page(&pdf, page)?;
        let (width, height) = page.render_dimensions();
        let scale = PDF_SCALE.min((max_pixels as f32 / (width * height)).sqrt());
        if scale < PDF_MIN_SCALE || !scale.is_finite() {
            return Err(ExtractError(format!(
                "the PDF page is {width} x {height} points, too large to render within the \
                 {max_pixels}-pixel decode limit"
            )));
        }
        let pixmap = hayro::render(
            page,
            &hayro::RenderCache::new(),
            &hayro::hayro_interpret::InterpreterSettings::default(),
            &hayro::RenderSettings::default(),
            &hayro::PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: hayro::vello_cpu::color::palette::css::WHITE,
            },
        );
        // The white background makes every pixel opaque, so the
        // premultiplied channels are the colour itself.
        let pixels = pixmap
            .data_as_u8_slice()
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[red, green, blue, _]| [red, green, blue])
            .collect();
        Ok(Self {
            width: u32::from(pixmap.width()),
            height: u32::from(pixmap.height()),
            channels: 3,
            pixels,
        })
    }

    /// A TIFF decoder positioned at one-based image `page` of `bytes`.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for bytes that do not parse as a TIFF or a
    /// page the file lacks.
    fn tiff_page(
        bytes: &[u8],
        page: u32,
    ) -> Result<tiff::decoder::Decoder<Cursor<&[u8]>>, ExtractError> {
        let mut decoder = tiff::decoder::Decoder::new(Cursor::new(bytes))
            .map_err(|error| unreadable(MediaFormat::Tiff, &error))?;
        let index = (page as usize)
            .checked_sub(1)
            .ok_or_else(|| ExtractError("TIFF pages start at 1".to_owned()))?;
        decoder
            .seek_to_image(index)
            .map_err(|_| ExtractError(format!("the TIFF has no page {page}")))?;
        Ok(decoder)
    }

    /// TIFF image `page`, already checked to be `width` x `height` within
    /// the pixel ceiling, as 8-bit RGB or RGBA; 16-bit samples keep their
    /// high byte.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a colour type other than 8- or 16-bit
    /// gray, gray with alpha, RGB, or RGBA, or bytes that do not decode.
    fn tiff_decode(bytes: &[u8], width: u32, height: u32, page: u32) -> Result<Self, ExtractError> {
        let mut decoder = Self::tiff_page(bytes, page)?;
        let channels = match decoder
            .colortype()
            .map_err(|error| unreadable(MediaFormat::Tiff, &error))?
        {
            tiff::ColorType::Gray(8 | 16) => 1,
            tiff::ColorType::GrayA(8 | 16) => 2,
            tiff::ColorType::RGB(8 | 16) => 3,
            tiff::ColorType::RGBA(8 | 16) => 4,
            other => {
                return Err(ExtractError(format!(
                    "a {other:?} TIFF cannot be opened; only 8- or 16-bit gray and RGB images can"
                )));
            }
        };
        let raw: Vec<u8> = match decoder
            .read_image()
            .map_err(|error| unreadable(MediaFormat::Tiff, &error))?
        {
            tiff::decoder::DecodingResult::U8(samples) => samples,
            tiff::decoder::DecodingResult::U16(samples) => samples
                .into_iter()
                .map(|sample| (sample >> 8) as u8)
                .collect(),
            _ => {
                return Err(ExtractError(
                    "only 8- or 16-bit TIFF samples can be opened".to_owned(),
                ));
            }
        };
        Ok(Self::from_channels(width, height, channels, raw))
    }

    /// The `width` x `height` region whose top-left pixel is (`x`, `y`).
    ///
    /// # Errors
    /// Returns [`ExtractError`] for an empty region or one that leaves the
    /// image.
    pub fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Result<Self, ExtractError> {
        let inside = width > 0
            && height > 0
            && x.checked_add(width)
                .is_some_and(|right| right <= self.width)
            && y.checked_add(height)
                .is_some_and(|bottom| bottom <= self.height);
        if !inside {
            return Err(ExtractError(format!(
                "the crop must be a non-empty region inside the {} x {} image",
                self.width, self.height
            )));
        }
        let stride = self.width as usize * self.channels;
        let pixels = (y..y + height)
            .flat_map(|row| {
                let start = row as usize * stride + x as usize * self.channels;
                self.pixels[start..start + width as usize * self.channels]
                    .iter()
                    .copied()
            })
            .collect();
        Ok(Self {
            width,
            height,
            channels: self.channels,
            pixels,
        })
    }

    /// This image averaged down by whole `factor` x `factor` boxes; edge
    /// boxes average the pixels they hold.
    #[must_use]
    pub fn shrink(&self, factor: u32) -> Self {
        let factor = factor.max(1);
        let (width, height) = (self.width.div_ceil(factor), self.height.div_ceil(factor));
        let mut pixels = Vec::with_capacity(width as usize * height as usize * self.channels);
        for top in (0..self.height).step_by(factor as usize) {
            for left in (0..self.width).step_by(factor as usize) {
                let rows = top..(top + factor).min(self.height);
                let columns = left..(left + factor).min(self.width);
                let count = rows.len() * columns.len();
                for channel in 0..self.channels {
                    let sum: usize = rows
                        .clone()
                        .flat_map(|row| columns.clone().map(move |column| (row, column)))
                        .map(|(row, column)| {
                            usize::from(
                                self.pixels[(row as usize * self.width as usize + column as usize)
                                    * self.channels
                                    + channel],
                            )
                        })
                        .sum();
                    pixels.push(u8::try_from(sum / count).unwrap_or(u8::MAX));
                }
            }
        }
        Self {
            width,
            height,
            channels: self.channels,
            pixels,
        }
    }

    /// The image as an 8-bit PNG.
    ///
    /// # Errors
    /// Returns [`ExtractError`] when the encoder fails, which in-memory
    /// encoding of valid pixels does not.
    pub fn png(&self) -> Result<Vec<u8>, ExtractError> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
        encoder.set_color(if self.channels == 4 {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        encoder.set_depth(png::BitDepth::Eight);
        let encoded = encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&self.pixels));
        encoded.map_err(|error| ExtractError(format!("the image cannot be encoded: {error}")))?;
        Ok(out)
    }
}

/// One bounded run of a CSV table's rows, projected onto named columns.
#[derive(Debug, Clone, PartialEq)]
pub struct TableSlice {
    /// Projected header names, in cell order.
    pub columns: Vec<String>,
    /// Each row's one-based source row number, the header being row 1, the
    /// location a citation names it by in the file's extracted units (a
    /// CSV record's first line, or an XLSX row's sheet), and its projected
    /// cells.
    pub rows: Vec<(u64, Locator, Vec<String>)>,
    /// The source row the next slice starts at, when one follows.
    pub next_row: Option<u64>,
}

impl TableSlice {
    /// Up to `limit` data rows of CSV `bytes` starting at source row
    /// `first`, projected onto `columns`, or every column when `None`.
    ///
    /// Records stream through the reader, so only the projected cells of the
    /// returned rows are kept; reading stops one record past the slice to
    /// learn whether more follow.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a table without a header row, a column
    /// the header lacks, or a record that does not parse.
    pub fn csv(
        bytes: &[u8],
        columns: Option<&[String]>,
        first: u64,
        limit: usize,
    ) -> Result<Self, ExtractError> {
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(false)
            .flexible(true)
            .from_reader(bytes);
        let mut records = reader.records();
        let header = records
            .next()
            .ok_or_else(|| ExtractError("the table has no header row".to_owned()))?
            .map_err(|error| unreadable(MediaFormat::Csv, &error))?;
        let header: Vec<String> = header.iter().map(str::to_owned).collect();
        let (columns, positions) = project(&header, columns)?;
        let mut rows = Vec::new();
        let mut next_row = None;
        for (row, record) in (2_u64..).zip(records) {
            if row < first {
                continue;
            }
            let record = record.map_err(|error| unreadable(MediaFormat::Csv, &error))?;
            if rows.len() == limit {
                next_row = Some(row);
                break;
            }
            let line = record.position().map_or(row, csv::Position::line);
            let line = u32::try_from(line).unwrap_or(u32::MAX);
            let cells = positions
                .iter()
                .map(|&at| record.get(at).unwrap_or_default().to_owned())
                .collect();
            rows.push((
                row,
                Locator::Lines {
                    start: line,
                    end: line,
                },
                cells,
            ));
        }
        Ok(Self {
            columns,
            rows,
            next_row,
        })
    }
}

impl TableSlice {
    /// Up to `limit` data rows of sheet `sheet` of XLSX `bytes`, or its
    /// first sheet, starting at sheet row `first`, projected onto `columns`,
    /// or every column when `None`.
    ///
    /// The sheet's first used row is its header; an empty header cell is
    /// named by its column letter. Cells read as their cached values: an
    /// integral number without a fraction, a boolean as `true` or `false`,
    /// an error as its code such as `#DIV/0!`, and an empty cell as empty
    /// text. The container must pass [`zip_guard`] under `limits`, which
    /// bounds the one sheet calamine holds in memory.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a container over the limits, bytes that
    /// do not read as XLSX, a missing or empty sheet, or a column the header
    /// lacks.
    pub fn xlsx(
        bytes: &[u8],
        limits: &ExtractLimits,
        sheet: Option<&str>,
        columns: Option<&[String]>,
        first: u64,
        limit: usize,
    ) -> Result<Self, ExtractError> {
        zip_guard(Cursor::new(bytes), limits)?;
        let mut workbook =
            Xlsx::new(Cursor::new(bytes)).map_err(|error| unreadable(MediaFormat::Xlsx, &error))?;
        let names = workbook.sheet_names();
        let index = match sheet {
            Some(name) => names.iter().position(|named| named == name).unwrap_or(0),
            None => 0,
        };
        let name = match sheet {
            Some(name) => name.to_owned(),
            None => names
                .into_iter()
                .next()
                .ok_or_else(|| ExtractError("the workbook has no sheets".to_owned()))?,
        };
        // Extraction lists sheets in workbook order, so the sheet's index
        // locates it; no locator names one row of a sheet.
        let located = Locator::JsonPointer(format!("/sheets/{index}"));
        let range = workbook
            .worksheet_range(&name)
            .map_err(|error| ExtractError(format!("the workbook has no sheet {name}: {error}")))?;
        let (top, left) = range
            .start()
            .ok_or_else(|| ExtractError(format!("sheet {name} is empty")))?;
        let mut grid = range.rows();
        let header: Vec<String> = grid
            .next()
            .ok_or_else(|| ExtractError(format!("sheet {name} is empty")))?
            .iter()
            .zip(left..)
            .map(|(cell, column)| match text(cell) {
                empty if empty.is_empty() => letter(column),
                named => named,
            })
            .collect();
        let (columns, positions) = project(&header, columns)?;
        let mut rows = Vec::new();
        let mut next_row = None;
        for (row, record) in (u64::from(top) + 2..).zip(grid) {
            if row < first {
                continue;
            }
            if rows.len() == limit {
                next_row = Some(row);
                break;
            }
            let cells = positions
                .iter()
                .map(|&at| record.get(at).map(text).unwrap_or_default())
                .collect();
            rows.push((row, located.clone(), cells));
        }
        Ok(Self {
            columns,
            rows,
            next_row,
        })
    }
}

/// `columns`, or every `header` name when `None`, beside each one's header
/// position.
///
/// # Errors
/// Returns [`ExtractError`] for a column the header lacks.
fn project(
    header: &[String],
    columns: Option<&[String]>,
) -> Result<(Vec<String>, Vec<usize>), ExtractError> {
    let Some(names) = columns else {
        return Ok((header.to_vec(), (0..header.len()).collect()));
    };
    let positions = names
        .iter()
        .map(|name| {
            header
                .iter()
                .position(|column| column == name)
                .ok_or_else(|| ExtractError(format!("the table has no column named {name}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((names.to_vec(), positions))
}

/// One XLSX cell's cached value as table text.
fn text(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::Error(error) => error.to_string(),
        Data::DateTime(value) => value.as_f64().to_string(),
        other => other.to_string(),
    }
}

/// The column letters of zero-based column `column`.
fn letter(column: u32) -> String {
    let mut letters = Vec::new();
    let mut rest = column + 1;
    while rest > 0 {
        letters.push(char::from(
            b'A' + u8::try_from((rest - 1) % 26).unwrap_or(0),
        ));
        rest = (rest - 1) / 26;
    }
    letters.iter().rev().collect()
}

/// The refusal of bytes that do not read as `format`.
/// Pixels per PDF point a page renders at: 144 dots per inch.
pub const PDF_SCALE: f32 = 2.0;

/// The smallest scale a PDF page renders at to fit the pixel ceiling, 18
/// dots per inch; a page needing less is refused rather than unreadable.
const PDF_MIN_SCALE: f32 = 0.25;

/// A `width` x `height` point page's pixel size at `scale`, rounded down as
/// the renderer sizes its canvas.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "page sizes are positive and far below u32::MAX pixels"
)]
fn scaled(width: f32, height: f32, scale: f32) -> (u32, u32) {
    ((width * scale) as u32, (height * scale) as u32)
}

fn unreadable(format: MediaFormat, error: &dyn std::fmt::Display) -> ExtractError {
    ExtractError(format!("the file does not read as {format}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4 x 2 RGB image whose pixels are 0..24 in row order.
    fn sample() -> Image {
        Image {
            width: 4,
            height: 2,
            channels: 3,
            pixels: (0..24).collect(),
        }
    }

    /// Crops keep exactly the region's pixels; a region leaving the image is
    /// refused; encoding round-trips through the PNG decoder.
    ///
    /// # Panics
    /// Panics when a crop, refusal, or round trip differs.
    #[test]
    fn crops_are_exact_regions_and_round_trip_as_png() {
        let region = sample().crop(1, 0, 2, 2).expect("inside");
        assert_eq!(
            region.pixels,
            [3, 4, 5, 6, 7, 8, 15, 16, 17, 18, 19, 20].to_vec()
        );
        assert!(sample().crop(3, 0, 2, 1).is_err());
        assert!(sample().crop(0, 0, 0, 1).is_err());
        let encoded = region.png().expect("encodes");
        assert_eq!(Image::dimensions(&encoded, MediaFormat::Png, 1), Ok((2, 2)));
        assert_eq!(
            Image::decode(&encoded, MediaFormat::Png, 1, 4).expect("decodes"),
            region
        );
        assert!(Image::decode(&encoded, MediaFormat::Png, 1, 3).is_err());
    }

    /// Shrinking averages whole boxes and the partial edge box.
    ///
    /// # Panics
    /// Panics when the averages differ.
    #[test]
    fn shrinking_averages_boxes() {
        let small = sample().crop(0, 0, 3, 2).expect("inside").shrink(2);
        assert_eq!((small.width, small.height), (2, 1));
        // Box (0..2, 0..2): pixels 0,1,4,5 -> channel 0 values 0,3,12,15.
        assert_eq!(small.pixels, [7, 8, 9, 12, 13, 14].to_vec());
    }

    /// Table slices project named columns, number source rows from the
    /// header, locate each record by its first line, also past a quoted
    /// line break, and report where the next slice starts.
    ///
    /// # Panics
    /// Panics when a slice or refusal differs, or a row's locator names no
    /// line of the file.
    #[test]
    fn table_slices_project_and_continue() {
        let table = b"id,label,score\n1,churn,0.91\n2,\"st\nay\",0.12\n3,churn,0.77\n";
        let lines = |line| Locator::Lines {
            start: line,
            end: line,
        };
        let columns = ["score".to_owned(), "id".to_owned()];
        let first = TableSlice::csv(table, Some(&columns), 2, 2).expect("reads");
        assert_eq!(first.columns, columns.to_vec());
        assert_eq!(
            first.rows,
            vec![
                (2, lines(2), vec!["0.91".to_owned(), "1".to_owned()]),
                (3, lines(3), vec!["0.12".to_owned(), "2".to_owned()]),
            ]
        );
        assert_eq!(first.next_row, Some(4));
        let rest = TableSlice::csv(table, Some(&columns), 4, 2).expect("reads");
        assert_eq!(
            rest.rows,
            vec![(4, lines(5), vec!["0.77".to_owned(), "3".to_owned()])]
        );
        assert_eq!(rest.next_row, None);
        let located = crate::extract::tests::lines(std::str::from_utf8(table).expect("utf-8"));
        for (_, locator, _) in first.rows.iter().chain(&rest.rows) {
            assert!(crate::extract::locates(&located, locator), "{locator:?}");
        }
        assert!(TableSlice::csv(table, Some(&["missing".to_owned()]), 2, 1).is_err());
        assert!(TableSlice::csv(b"", None, 2, 1).is_err());
    }

    /// A GIF's pages are its frames, each decoded over the ones before it;
    /// a page past the last frame, or past page 1 of a PNG, is refused.
    ///
    /// # Panics
    /// Panics when a frame's pixels or a refusal differ.
    #[test]
    fn gif_pages_are_frames() {
        let mut gif = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut gif, 2, 2, &[]).expect("header");
            for colour in [[255, 0, 0], [0, 0, 255]] {
                let mut frame = gif::Frame {
                    width: 2,
                    height: 2,
                    buffer: std::borrow::Cow::Owned(vec![0; 4]),
                    palette: Some(colour.to_vec()),
                    ..gif::Frame::default()
                };
                frame.delay = 1;
                encoder.write_frame(&frame).expect("frame");
            }
        }
        assert_eq!(Image::dimensions(&gif, MediaFormat::Gif, 1), Ok((2, 2)));
        let second = Image::decode(&gif, MediaFormat::Gif, 2, 4).expect("frame 2");
        assert_eq!((second.channels, second.pixels), (3, [0, 0, 255].repeat(4)));
        let first = Image::decode(&gif, MediaFormat::Gif, 1, 4).expect("frame 1");
        assert_eq!(first.pixels, [255, 0, 0].repeat(4));
        assert!(Image::decode(&gif, MediaFormat::Gif, 3, 4).is_err());
        let png = sample().png().expect("encodes");
        assert!(Image::decode(&png, MediaFormat::Png, 2, 8).is_err());
    }

    /// Partial frames are disposed of as they declare before the next frame
    /// is drawn: a Background frame's area clears to transparent and a
    /// Previous frame's canvas is restored, so a later frame never shows a
    /// patch an earlier one was meant to remove.
    ///
    /// # Panics
    /// Panics when a later frame keeps a disposed patch or the frame count differs.
    #[test]
    fn gif_frames_honour_partial_frame_disposal() {
        let (red, blue, green) = ([255, 0, 0], [0, 0, 255], [0, 255, 0]);
        let gif_of = |patch: gif::DisposalMethod| {
            let mut gif = Vec::new();
            {
                let mut encoder = gif::Encoder::new(&mut gif, 2, 2, &[]).expect("header");
                let frame = |left, top, width, height, colour: [u8; 3], dispose| gif::Frame {
                    left,
                    top,
                    width,
                    height,
                    dispose,
                    delay: 1,
                    buffer: std::borrow::Cow::Owned(vec![0; usize::from(width * height)]),
                    palette: Some(colour.to_vec()),
                    ..gif::Frame::default()
                };
                for frame in [
                    frame(0, 0, 2, 2, blue, gif::DisposalMethod::Keep),
                    frame(0, 0, 1, 1, red, patch),
                    frame(1, 1, 1, 1, green, gif::DisposalMethod::Keep),
                ] {
                    encoder.write_frame(&frame).expect("frame");
                }
            }
            gif
        };

        assert_eq!(
            Image::pages(&gif_of(gif::DisposalMethod::Keep), MediaFormat::Gif),
            Ok(3)
        );
        let kept = Image::decode(&gif_of(gif::DisposalMethod::Keep), MediaFormat::Gif, 3, 4)
            .expect("frame 3");
        assert_eq!(kept.pixels, [red, blue, blue, green].concat());
        let patched = gif_of(gif::DisposalMethod::Background);
        let shown = Image::decode(&patched, MediaFormat::Gif, 2, 4).expect("frame 2");
        assert_eq!(
            shown.pixels,
            [red, blue, blue, blue].concat(),
            "shown before disposal"
        );
        let cleared = Image::decode(&patched, MediaFormat::Gif, 3, 4).expect("frame 3");
        assert_eq!(
            (cleared.channels, cleared.pixels),
            (
                4,
                [[0; 4], [0, 0, 255, 255], [0, 0, 255, 255], [0, 255, 0, 255]].concat()
            )
        );
        let restored = Image::decode(
            &gif_of(gif::DisposalMethod::Previous),
            MediaFormat::Gif,
            3,
            4,
        )
        .expect("frame 3");
        assert_eq!(restored.pixels, [blue, blue, blue, green].concat());
    }

    /// A sample of the verifier building-block fixtures.
    fn sample_file(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/../../../fixtures/cards/verifier_building_blocks/samples/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture")
    }

    /// A TIFF's pages are its images, each decoded at its own size; a page
    /// past the last or before the first is refused, as is one over the
    /// pixel ceiling.
    ///
    /// # Panics
    /// Panics when a page's pixels, the page count, or a refusal differ.
    #[test]
    fn tiff_pages_are_images() {
        let tiff = sample_file("plot-pages.tiff");
        let (red, blue, green) = ([255, 0, 0], [0, 0, 255], [0, 255, 0]);
        assert_eq!(Image::dimensions(&tiff, MediaFormat::Tiff, 2), Ok((4, 2)));
        let first = Image::decode(&tiff, MediaFormat::Tiff, 1, 4).expect("page 1");
        assert_eq!((first.width, first.pixels), (2, green.repeat(4)));
        let second = Image::decode(&tiff, MediaFormat::Tiff, 2, 8).expect("page 2");
        assert_eq!(second.pixels, [red, red, blue, blue].concat().repeat(2));
        for page in [0, 3] {
            assert!(
                Image::decode(&tiff, MediaFormat::Tiff, page, 8).is_err(),
                "{page}"
            );
        }
        assert!(Image::decode(&tiff, MediaFormat::Tiff, 2, 7).is_err());
        assert_eq!(Image::pages(&tiff, MediaFormat::Tiff), Ok(2));
        assert!(Image::decode(b"II*\0garbage", MediaFormat::Tiff, 1, 8).is_err());
    }

    /// A PDF page renders on white at the PDF scale: page 2's red left half
    /// is red and its unpainted right half white, page 1 is blue
    /// throughout. A missing page is refused, and a ceiling too small for
    /// the default scale renders the page smaller rather than refusing it.
    ///
    /// # Panics
    /// Panics when rendered pixels or a refusal differ.
    #[test]
    fn pdf_pages_render_to_pixels() {
        let pdf = sample_file("plot-pages.pdf");
        assert_eq!(Image::dimensions(&pdf, MediaFormat::Pdf, 2), Ok((40, 20)));
        let page = Image::decode(&pdf, MediaFormat::Pdf, 2, 1 << 20).expect("page 2");
        assert_eq!((page.width, page.height, page.channels), (40, 20, 3));
        let at = |image: &Image, x: usize, y: usize| {
            let start = (y * image.width as usize + x) * 3;
            image.pixels[start..start + 3].to_vec()
        };
        assert_eq!(at(&page, 5, 10), [255, 0, 0], "the painted half is red");
        assert_eq!(
            at(&page, 35, 10),
            [255, 255, 255],
            "the unpainted half is white"
        );
        let first = Image::decode(&pdf, MediaFormat::Pdf, 1, 1 << 20).expect("page 1");
        assert_eq!(at(&first, 35, 10), [0, 0, 255]);
        let small = Image::decode(&pdf, MediaFormat::Pdf, 2, 200).expect("fits smaller");
        assert!(
            u64::from(small.width) * u64::from(small.height) <= 200,
            "{small:?}"
        );
        for page in [0, 3] {
            assert!(Image::decode(&pdf, MediaFormat::Pdf, page, 1 << 20).is_err());
            assert!(Image::dimensions(&pdf, MediaFormat::Pdf, page).is_err());
        }
        assert!(
            Image::decode(&pdf, MediaFormat::Pdf, 2, 1).is_err(),
            "below the least scale"
        );
        assert!(Image::decode(b"%PDF-1.4 broken", MediaFormat::Pdf, 1, 1 << 20).is_err());
    }

    /// A sheet reads as a table: its first row names the columns, an empty
    /// header by its letter, cells read as their cached values, and each
    /// row is located by its sheet in the workbook's extraction.
    ///
    /// # Panics
    /// Panics when the fixture is missing or a slice differs.
    #[test]
    fn xlsx_sheets_read_as_tables() {
        let book = std::fs::read(format!(
            "{}/../../../fixtures/cards/verifier_building_blocks/samples/sample.xlsx",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture");
        let limits = ExtractLimits::default();
        let sheet = TableSlice::xlsx(&book, &limits, Some("Refunds"), None, 2, 2).expect("reads");
        let output = crate::extract::Extraction::new(&limits)
            .run(&book, MediaFormat::Xlsx)
            .expect("extracts");
        let wyrd_spec::card::verifier::extract::ExtractOutput::Xlsx { sheets } = &output else {
            panic!("not a workbook");
        };
        let index = sheets
            .iter()
            .position(|sheet| sheet.name == "Refunds")
            .expect("the sheet extracts");
        let located = Locator::JsonPointer(format!("/sheets/{index}"));
        assert!(crate::extract::locates(
            &crate::extract::tests::units(&output, &book),
            &located
        ));
        assert_eq!(sheet.columns, ["Days", "B", "C", "D"]);
        assert_eq!(
            sheet.rows,
            vec![
                (
                    2,
                    located.clone(),
                    vec![String::new(), "30".to_owned(), String::new(), String::new()]
                ),
                (
                    3,
                    located,
                    vec![
                        String::new(),
                        String::new(),
                        "#DIV/0!".to_owned(),
                        String::new()
                    ]
                ),
            ]
        );
        assert_eq!(sheet.next_row, Some(4));
        assert!(TableSlice::xlsx(&book, &limits, Some("Missing"), None, 2, 2).is_err());
        assert!(TableSlice::xlsx(b"not a zip", &limits, None, None, 2, 2).is_err());
    }
}
