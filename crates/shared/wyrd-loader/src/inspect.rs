//! Bounded selections of one file: an image's pixels and a table's cells.
//!
//! `artifacts.open` reads a selection, never a whole document: [`Image`]
//! decodes a PNG or JPEG under a pixel ceiling, crops it, and shrinks it to
//! fit a media budget, and [`TableSlice`] streams CSV records, keeping only
//! the projected cells of a bounded run of rows. Both are pure and
//! synchronous; the caller owns the bytes, their identity, and the budgets.

use std::io::Cursor;

use wyrd_spec::MediaFormat;

use crate::ExtractError;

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
    /// The width and height `bytes` of `format` declare, read from the
    /// header alone.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a format that is not PNG or JPEG, or
    /// bytes whose header does not parse as it.
    pub fn dimensions(bytes: &[u8], format: MediaFormat) -> Result<(u32, u32), ExtractError> {
        match format {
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

    /// Decode `bytes` of `format`, refusing before any pixel is decoded an
    /// image of more than `max_pixels` pixels.
    ///
    /// # Errors
    /// Returns [`ExtractError`] for a non-image format, an image over the
    /// ceiling, or bytes that do not decode.
    pub fn decode(
        bytes: &[u8],
        format: MediaFormat,
        max_pixels: u64,
    ) -> Result<Self, ExtractError> {
        let (width, height) = Self::dimensions(bytes, format)?;
        if u64::from(width) * u64::from(height) > max_pixels {
            return Err(ExtractError(format!(
                "the image is {width} x {height}, more than the {max_pixels}-pixel decode limit"
            )));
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
        Ok(Self {
            width,
            height,
            channels: if matches!(channels, 2 | 4) { 4 } else { 3 },
            pixels,
        })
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSlice {
    /// Projected header names, in cell order.
    pub columns: Vec<String>,
    /// Each row's one-based source row number, the header being row 1, and
    /// its projected cells.
    pub rows: Vec<(u64, Vec<String>)>,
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
        let (columns, positions) = match columns {
            None => (
                header.iter().map(str::to_owned).collect(),
                (0..header.len()).collect(),
            ),
            Some(names) => {
                let positions = names
                    .iter()
                    .map(|name| {
                        header
                            .iter()
                            .position(|column| column == name)
                            .ok_or_else(|| {
                                ExtractError(format!("the table has no column named {name}"))
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                (names.to_vec(), positions)
            }
        };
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
            let cells = positions
                .iter()
                .map(|&at| record.get(at).unwrap_or_default().to_owned())
                .collect();
            rows.push((row, cells));
        }
        Ok(Self {
            columns,
            rows,
            next_row,
        })
    }
}

/// The refusal of bytes that do not read as `format`.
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
        assert_eq!(Image::dimensions(&encoded, MediaFormat::Png), Ok((2, 2)));
        assert_eq!(
            Image::decode(&encoded, MediaFormat::Png, 4).expect("decodes"),
            region
        );
        assert!(Image::decode(&encoded, MediaFormat::Png, 3).is_err());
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
    /// header, and report where the next slice starts.
    ///
    /// # Panics
    /// Panics when a slice or refusal differs.
    #[test]
    fn table_slices_project_and_continue() {
        let table = b"id,label,score\n1,churn,0.91\n2,stay,0.12\n3,churn,0.77\n";
        let columns = ["score".to_owned(), "id".to_owned()];
        let first = TableSlice::csv(table, Some(&columns), 2, 2).expect("reads");
        assert_eq!(first.columns, columns.to_vec());
        assert_eq!(
            first.rows,
            vec![
                (2, vec!["0.91".to_owned(), "1".to_owned()]),
                (3, vec!["0.12".to_owned(), "2".to_owned()]),
            ]
        );
        assert_eq!(first.next_row, Some(4));
        let rest = TableSlice::csv(table, Some(&columns), 4, 2).expect("reads");
        assert_eq!(
            rest.rows,
            vec![(4, vec!["0.77".to_owned(), "3".to_owned()])]
        );
        assert_eq!(rest.next_row, None);
        assert!(TableSlice::csv(table, Some(&["missing".to_owned()]), 2, 1).is_err());
        assert!(TableSlice::csv(b"", None, 2, 1).is_err());
    }
}
