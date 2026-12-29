//! Independent Zstd frames and the bounded reader that decodes only the ones asked for.

use std::ops::Range;

use zstd::bulk::Compressor;
use zstd::zstd_safe::{DCtx, compress_bound};

use super::HistoryError;
use super::budget::{BYTE_INTERVAL, Budget, Meter, Stop};

/// Uncompressed target of one frame.
pub(super) const FRAME_BYTES: usize = BYTE_INTERVAL;
/// Compression level of every frame.
pub(super) const ZSTD_LEVEL: i32 = 3;
/// Charge for one compression context at [`ZSTD_LEVEL`] over [`FRAME_BYTES`] inputs.
///
/// Zstd allocates its context lazily and offers no stable estimate, so the ceiling is fixed here
/// and a test holds the real context under it.
pub(super) const COMPRESSOR_BYTES: usize = 1024 * 1024;
/// Charge for one decompression context.
pub(super) const DECOMPRESSOR_BYTES: usize = 256 * 1024;

/// One compressed frame.
#[derive(Debug)]
pub(super) struct Frame {
    /// Compressed bytes, with no spare capacity.
    pub(super) bytes: Box<[u8]>,
    /// Uncompressed length, at most [`FRAME_BYTES`].
    pub(super) raw_len: u32,
}

/// Where one byte string starts in a region's frames.
///
/// It continues into the following frames when it is longer than what is left of the first.
#[derive(Clone, Copy, Debug)]
pub(super) struct Span {
    /// First frame.
    pub(super) frame: u32,
    /// Uncompressed offset within that frame.
    pub(super) offset: u32,
    /// Uncompressed length.
    pub(super) len: u32,
}

/// Bytes that `count` frames need at most beyond their uncompressed content.
pub(super) fn frame_overhead(count: usize) -> usize {
    count * (compress_bound(FRAME_BYTES) - FRAME_BYTES + size_of::<Frame>())
}

/// The compression scratch one build allocates up front and reuses for every frame.
pub(super) struct FrameEncoder {
    /// Zstd context.
    zstd: Compressor<'static>,
    /// Uncompressed bytes of the open frame.
    raw: Vec<u8>,
    /// Destination large enough for any frame.
    packed: Vec<u8>,
}

impl FrameEncoder {
    /// Bytes to charge for one encoder.
    pub(super) fn charge() -> usize {
        COMPRESSOR_BYTES + FRAME_BYTES + compress_bound(FRAME_BYTES)
    }

    /// Allocate the scratch, whose [`Self::charge`] the caller has already admitted.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Codec`] when Zstd cannot create a context.
    pub(super) fn new() -> Result<Self, HistoryError> {
        Ok(Self {
            zstd: Compressor::new(ZSTD_LEVEL).map_err(|_| HistoryError::Codec)?,
            raw: Vec::with_capacity(FRAME_BYTES),
            packed: Vec::with_capacity(compress_bound(FRAME_BYTES)),
        })
    }

    /// Bytes the Zstd context holds now.
    #[cfg(test)]
    pub(super) fn context_bytes(&mut self) -> usize {
        self.zstd.context_mut().sizeof()
    }

    /// Start a sequence of frames charged to `budget`.
    pub(super) fn frames<'a>(&'a mut self, budget: &'a mut Budget) -> FrameWriter<'a> {
        self.raw.clear();
        FrameWriter {
            scratch: self,
            budget,
            frames: Vec::new(),
        }
    }
}

/// Packs byte strings into consecutive frames.
///
/// The caller closes the open frame wherever bytes must not share one, such as between security
/// classes.
pub(super) struct FrameWriter<'a> {
    /// Reused compression scratch.
    scratch: &'a mut FrameEncoder,
    /// Budget the finished frames are charged to.
    pub(super) budget: &'a mut Budget,
    /// Closed frames.
    frames: Vec<Frame>,
}

impl FrameWriter<'_> {
    /// Reserve the frame list for a known `count`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when it does not fit.
    pub(super) fn expect(&mut self, count: usize) -> Result<(), Stop> {
        self.frames = self.budget.exact(count)?;
        Ok(())
    }

    /// The position of the next byte.
    pub(super) fn position(&self) -> (usize, usize) {
        (self.frames.len(), self.scratch.raw.len())
    }

    /// Append `bytes`, closing each frame as it fills.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::close`].
    pub(super) fn put(&mut self, mut bytes: &[u8], meter: &mut Meter<'_>) -> Result<(), Stop> {
        while !bytes.is_empty() {
            let room = FRAME_BYTES - self.scratch.raw.len();
            let (head, rest) = bytes.split_at(bytes.len().min(room));
            meter.bytes(head.len())?;
            self.scratch.raw.extend_from_slice(head);
            if self.scratch.raw.len() == FRAME_BYTES {
                self.close(meter)?;
            }
            bytes = rest;
        }
        Ok(())
    }

    /// Append `bytes` without splitting them over a frame boundary unless they exceed a frame,
    /// in which case they get frames of their own. Returns where they start.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::close`].
    pub(super) fn place(
        &mut self,
        bytes: &[u8],
        meter: &mut Meter<'_>,
    ) -> Result<(usize, usize), Stop> {
        if self.scratch.raw.len() + bytes.len() > FRAME_BYTES {
            self.close(meter)?;
        }
        let start = self.position();
        self.put(bytes, meter)?;
        if bytes.len() > FRAME_BYTES {
            self.close(meter)?;
        }
        Ok(start)
    }

    /// Compress and store the open frame, if it holds anything.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the frame does not fit the budget and [`Stop::Fail`] on
    /// cancellation or a Zstd failure.
    pub(super) fn close(&mut self, meter: &mut Meter<'_>) -> Result<(), Stop> {
        let raw_len = self.scratch.raw.len();
        if raw_len == 0 {
            return Ok(());
        }
        meter.bytes(raw_len)?;
        self.scratch
            .zstd
            .compress_to_buffer(&self.scratch.raw, &mut self.scratch.packed)
            .map_err(|_| HistoryError::Codec)?;
        self.scratch.raw.clear();
        self.budget.reserve(&mut self.frames, 1, meter)?;
        // Poorly compressible content can grow past one interval, so the copy is split.
        let mut bytes = self.budget.exact(self.scratch.packed.len())?;
        self.budget
            .append(&mut bytes, &self.scratch.packed, meter)?;
        self.frames.push(Frame {
            bytes: bytes.into_boxed_slice(),
            raw_len: u32::try_from(raw_len).map_err(|_| HistoryError::Codec)?,
        });
        Ok(())
    }

    /// Close the last frame and return all of them without spare capacity.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::close`].
    pub(super) fn finish(mut self, meter: &mut Meter<'_>) -> Result<Box<[Frame]>, Stop> {
        self.close(meter)?;
        self.budget.fit(self.frames, meter)
    }
}

/// Compressed payload bytes of `frames`, without their headers.
///
/// # Errors
///
/// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
pub(super) fn compressed_bytes(
    frames: &[Frame],
    meter: &mut Meter<'_>,
) -> Result<usize, HistoryError> {
    let mut bytes = 0;
    for frame in frames {
        meter.entries(1)?;
        bytes += frame.bytes.len();
    }
    Ok(bytes)
}

/// Counts the replay scratch alive on this thread, so a test can see a charge returned too soon.
#[cfg(test)]
#[derive(Debug)]
pub(super) struct Live(());

#[cfg(test)]
thread_local! {
    /// [`Live`] markers created and not dropped on this thread.
    static LIVE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl Live {
    /// Markers alive on this thread.
    pub(super) fn count() -> usize {
        LIVE.get()
    }
}

#[cfg(test)]
impl Default for Live {
    /// Count one more owner of replay scratch.
    fn default() -> Self {
        LIVE.set(LIVE.get() + 1);
        Self(())
    }
}

#[cfg(test)]
impl Drop for Live {
    /// Count one owner of replay scratch less.
    fn drop(&mut self) {
        LIVE.set(LIVE.get() - 1);
    }
}

/// The decompression context one replay allocates up front.
pub(super) struct FrameDecoder {
    /// Zstd context.
    zstd: DCtx<'static>,
    /// Uncompressed bytes produced so far.
    pub(super) decoded_bytes: usize,
    /// Compressed frames decoded so far, by address, in call order.
    #[cfg(test)]
    pub(super) calls: Vec<*const u8>,
    /// Marks the context as allocated.
    #[cfg(test)]
    _live: Live,
}

impl FrameDecoder {
    /// Allocate the context, whose [`DECOMPRESSOR_BYTES`] the caller has already admitted.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Codec`] when Zstd cannot create a context.
    pub(super) fn new() -> Result<Self, HistoryError> {
        Ok(Self {
            zstd: DCtx::try_create().ok_or(HistoryError::Codec)?,
            decoded_bytes: 0,
            #[cfg(test)]
            calls: Vec::new(),
            #[cfg(test)]
            _live: Live::default(),
        })
    }

    /// Bytes the Zstd context holds now.
    #[cfg(test)]
    pub(super) fn context_bytes(&self) -> usize {
        self.zstd.sizeof()
    }

    /// Append the content of `frame` to `out`, which has room for it.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the frame does not decode to its recorded length
    /// and [`HistoryError::Cancelled`] on cancellation.
    fn decode(
        &mut self,
        frame: &Frame,
        out: &mut Vec<u8>,
        meter: &mut Meter<'_>,
    ) -> Result<(), HistoryError> {
        let raw_len = frame.raw_len as usize;
        meter.bytes(raw_len)?;
        let start = out.len();
        out.resize(start + raw_len, 0);
        // Decompressing passes over the same bytes again.
        meter.bytes(raw_len)?;
        #[cfg(test)]
        self.calls.push(frame.bytes.as_ptr());
        let written = self
            .zstd
            .decompress(&mut out[start..], &frame.bytes)
            .map_err(|_| HistoryError::Corrupt)?;
        if written != raw_len {
            return Err(HistoryError::Corrupt);
        }
        self.decoded_bytes += raw_len;
        Ok(())
    }
}

/// Where one frame's content is, if it has been asked for.
#[derive(Clone, Copy, Debug)]
enum Slot {
    /// Not needed so far.
    Idle,
    /// Needed by the next [`DecodedFrames::load`].
    Wanted,
    /// Decoded at this offset of the shared buffer.
    At(usize),
}

/// The decoded frames of one region during one replay.
///
/// Each frame is decoded at most once. Frames loaded together and adjacent in the region are
/// adjacent in the buffer, so a byte string crossing them is one slice.
pub(super) struct DecodedFrames<'a> {
    /// The region's frames.
    frames: &'a [Frame],
    /// State of each frame.
    slots: Vec<Slot>,
    /// Decoded content.
    bytes: Vec<u8>,
}

impl<'a> DecodedFrames<'a> {
    /// Prepare to read `frames`, decoding nothing yet.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the frame states do not fit and [`Stop::Fail`] on
    /// cancellation.
    pub(super) fn new(
        frames: &'a [Frame],
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<Self, Stop> {
        let mut slots = budget.exact(frames.len())?;
        budget.fill(&mut slots, frames.len(), Slot::Idle, meter)?;
        Ok(Self {
            frames,
            slots,
            bytes: Vec::new(),
        })
    }

    /// Ask for every frame that holds part of `span`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the span starts outside its first frame, continues
    /// past a frame that was closed early or leaves the region, and [`HistoryError::Cancelled`]
    /// on cancellation.
    pub(super) fn want(&mut self, span: Span, meter: &mut Meter<'_>) -> Result<(), HistoryError> {
        let mut index = span.frame as usize;
        let first = self.frames.get(index).ok_or(HistoryError::Corrupt)?;
        if span.offset >= first.raw_len {
            return Err(HistoryError::Corrupt);
        }
        let mut end = span.offset as usize + span.len as usize;
        loop {
            meter.entries(1)?;
            let frame = self.frames.get(index).ok_or(HistoryError::Corrupt)?;
            if let Slot::Idle = self.slots[index] {
                self.slots[index] = Slot::Wanted;
            }
            let held = frame.raw_len as usize;
            if end <= held {
                return Ok(());
            }
            // Only a full frame is continued. A shorter one ends a class or a placed string.
            if held != FRAME_BYTES {
                return Err(HistoryError::Corrupt);
            }
            end -= held;
            index += 1;
        }
    }

    /// Ask for the frames holding `range` of a stream packed without gaps from the first frame.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::want`].
    pub(super) fn want_range(
        &mut self,
        range: Range<usize>,
        meter: &mut Meter<'_>,
    ) -> Result<(), HistoryError> {
        if range.is_empty() {
            return Ok(());
        }
        for index in range.start / FRAME_BYTES..=(range.end - 1) / FRAME_BYTES {
            meter.entries(1)?;
            let slot = self.slots.get_mut(index).ok_or(HistoryError::Corrupt)?;
            if let Slot::Idle = slot {
                *slot = Slot::Wanted;
            }
        }
        Ok(())
    }

    /// Decode every wanted frame once, in region order.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the content does not fit and [`Stop::Fail`] on cancellation
    /// or corruption, which includes a wanted frame recorded as longer than [`FRAME_BYTES`].
    pub(super) fn load(
        &mut self,
        decoder: &mut FrameDecoder,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        let mut total = 0;
        for (slot, frame) in self.slots.iter().zip(self.frames) {
            meter.entries(1)?;
            if let Slot::Wanted = slot {
                if frame.raw_len as usize > FRAME_BYTES {
                    return Err(HistoryError::Corrupt.into());
                }
                total += frame.raw_len as usize;
            }
        }
        budget.reserve(&mut self.bytes, total, meter)?;
        for (slot, frame) in self.slots.iter_mut().zip(self.frames) {
            meter.entries(1)?;
            if let Slot::Wanted = slot {
                *slot = Slot::At(self.bytes.len());
                decoder.decode(frame, &mut self.bytes, meter)?;
            }
        }
        Ok(())
    }

    /// Where the content of loaded frame `index` starts, for a read of its first `end` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] for a frame that was never loaded or is shorter, whose
    /// neighbor in the buffer must not be read in its place.
    fn loaded(&self, index: usize, end: usize) -> Result<usize, HistoryError> {
        match (self.slots.get(index), self.frames.get(index)) {
            (Some(Slot::At(start)), Some(frame)) if end <= frame.raw_len as usize => Ok(*start),
            _ => Err(HistoryError::Corrupt),
        }
    }

    /// The range of [`Self::content`] holding a loaded `span`, which [`Self::want`] accepted.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the span was not loaded or leaves the content.
    pub(super) fn locate(&self, span: Span) -> Result<Range<usize>, HistoryError> {
        let start = self.loaded(span.frame as usize, span.offset as usize)? + span.offset as usize;
        let end = start + span.len as usize;
        if end > self.bytes.len() {
            return Err(HistoryError::Corrupt);
        }
        Ok(start..end)
    }

    /// Drop the decoded content and return its charge.
    pub(super) fn release(self, budget: &mut Budget) {
        budget.release(self.slots.capacity() * size_of::<Slot>() + self.bytes.capacity());
    }

    /// Everything decoded so far.
    pub(super) fn content(&self) -> &[u8] {
        &self.bytes
    }

    /// The `N` bytes at `at` of a stream packed without gaps from the first frame.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when they were not loaded.
    pub(super) fn read<const N: usize>(&self, at: usize) -> Result<[u8; N], HistoryError> {
        let mut bytes = [0; N];
        for (at, byte) in (at..).zip(&mut bytes) {
            let loaded = self.loaded(at / FRAME_BYTES, at % FRAME_BYTES + 1)? + at % FRAME_BYTES;
            *byte = *self.bytes.get(loaded).ok_or(HistoryError::Corrupt)?;
        }
        Ok(bytes)
    }

    /// Append `range` of a stream packed without gaps from the first frame to `out`, which has
    /// room for it.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Corrupt`] when the range was not loaded and
    /// [`HistoryError::Cancelled`] on cancellation.
    pub(super) fn copy_range(
        &self,
        range: Range<usize>,
        out: &mut Vec<u8>,
        meter: &mut Meter<'_>,
    ) -> Result<(), HistoryError> {
        let mut at = range.start;
        while at < range.end {
            let index = at / FRAME_BYTES;
            let offset = at % FRAME_BYTES;
            let step = (FRAME_BYTES - offset).min(range.end - at);
            let start = self.loaded(index, offset + step)? + offset;
            let chunk = self
                .bytes
                .get(start..start + step)
                .ok_or(HistoryError::Corrupt)?;
            meter.bytes(step)?;
            out.extend_from_slice(chunk);
            at += step;
        }
        Ok(())
    }
}
