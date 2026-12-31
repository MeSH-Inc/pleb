use super::http1::header::{HeaderMap, CONTENT_ENCODING};
use super::http1::{Http1Error, Http1Response};
use brotli_decompressor::{
    Allocator, BrotliDecoderErrorCode, BrotliDecoderParameter, BrotliDecompressStream,
    BrotliResult, BrotliState, HuffmanCode, SliceWrapper, StandardAlloc,
};
use flate2::write::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use std::io::{self, Write};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

const MAX_CONTENT_ENCODING_LAYERS: usize = 4;
// Cap memory-heavy decoders (`br`, and future `zstd`) to at most 1 layer to prevent
// multi-layer sliding-window amplification within `MAX_CONTENT_ENCODING_LAYERS`.
const MAX_HEAVY_CONTENT_ENCODING_LAYERS: usize = 1;
// RFC 7932 standard maximum Brotli window is 2^24 (16 MiB). Large-window Brotli (up to 1 GiB)
// is explicitly disabled via `BROTLI_DECODER_PARAM_LARGE_WINDOW = 0`.
const MAX_BROTLI_SINGLE_ALLOC_BYTES: usize = 16 * 1024 * 1024 + 4096;
// `BrotliEnsureRingBuffer` allocates the new ring buffer before freeing the previous one, so
// an 8 MiB -> 16 MiB resize briefly holds ~24 MiB plus small Huffman/block-tree tables.
const MAX_BROTLI_TOTAL_LIVE_BYTES: usize = 26 * 1024 * 1024;
const BROTLI_OUTPUT_SCRATCH_BYTES: usize = 8 * 1024;
// RFC 9659 §3 caps HTTP `zstd` frame windows at 8 MiB (overriding `ruzstd`'s 128 MiB default).
const MAX_ZSTD_WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ZSTD_FRAMES: usize = 64;
const ZSTD_MAGIC: u32 = 0xFD2F_B528;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentEncoding {
    Gzip,
    Deflate,
    Brotli,
    Zstd,
}

impl ContentEncoding {
    const fn is_heavy_window(self) -> bool {
        matches!(self, Self::Brotli | Self::Zstd)
    }
}

#[derive(Debug)]
pub(crate) enum BodyReadError {
    Transport(Http1Error),
    TooLarge { limit_bytes: usize },
    Decode(String),
    UnsupportedEncoding(String),
}

struct BoundedVecWriter {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl BoundedVecWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            exceeded: false,
        }
    }
}

impl Write for BoundedVecWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // A tiny input can emit many output blocks. Avoid Interrupted here:
        // Write::write_all would retry it indefinitely on cancellation.
        if crate::work::checkpoint().is_err() {
            return Err(io::Error::other("HTTP decompression cancelled"));
        }
        let remaining = self.limit.saturating_sub(self.buf.len());
        if data.len() > remaining {
            self.exceeded = true;
            return Err(io::Error::other("decompressed body exceeded size limit"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Parses `Content-Encoding` headers into the ordered list of applied encodings.
///
/// Returns `Ok(None)` when no decoding is required (absent header or `identity` only),
/// and `Err(BodyReadError::UnsupportedEncoding(_))` for unknown or non-ASCII encodings so
/// raw compressed bytes are never passed unmodified to downstream extractors.
///
/// Note on `zstd`: decodes unsolicited `Content-Encoding: zstd` via `ruzstd >= 0.9.1` (fixing
/// `RUSTSEC-2026-0344`) with an explicit RFC 9659 §3 `<= 8 MiB` pre-allocation window cap,
/// per-block draining, and `MAX_HEAVY_CONTENT_ENCODING_LAYERS = 1`. Negotiated `Accept-Encoding`
/// stays `gzip, deflate, br`: asking for `zstd` too needs a new page cache version
/// (`docs/60-structural-hardening-roadmap.md` §W4b).
pub(crate) fn parse_content_encodings(
    headers: &HeaderMap,
) -> Result<Option<Vec<ContentEncoding>>, BodyReadError> {
    let mut encodings = Vec::new();
    let mut heavy_layers = 0usize;
    for value in headers.get_all(CONTENT_ENCODING) {
        let Ok(raw) = value.to_str() else {
            return Err(BodyReadError::UnsupportedEncoding(
                "invalid non-ASCII Content-Encoding header".to_string(),
            ));
        };
        for token in raw.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("identity") {
                continue;
            }
            let enc = if trimmed.eq_ignore_ascii_case("gzip")
                || trimmed.eq_ignore_ascii_case("x-gzip")
            {
                ContentEncoding::Gzip
            } else if trimmed.eq_ignore_ascii_case("deflate") {
                ContentEncoding::Deflate
            } else if trimmed.eq_ignore_ascii_case("br") {
                ContentEncoding::Brotli
            } else if trimmed.eq_ignore_ascii_case("zstd") {
                ContentEncoding::Zstd
            } else {
                return Err(BodyReadError::UnsupportedEncoding(format!(
                    "unsupported Content-Encoding '{trimmed}' (supported: gzip, deflate, br, zstd, identity)"
                )));
            };
            if enc.is_heavy_window() {
                heavy_layers += 1;
                if heavy_layers > MAX_HEAVY_CONTENT_ENCODING_LAYERS {
                    return Err(BodyReadError::Decode(format!(
                        "Content-Encoding exceeded {MAX_HEAVY_CONTENT_ENCODING_LAYERS} brotli/zstd layer"
                    )));
                }
            }
            encodings.push(enc);
            if encodings.len() > MAX_CONTENT_ENCODING_LAYERS {
                return Err(BodyReadError::Decode(format!(
                    "Content-Encoding exceeded {MAX_CONTENT_ENCODING_LAYERS} stacked layers"
                )));
            }
        }
    }
    if encodings.is_empty() {
        Ok(None)
    } else {
        Ok(Some(encodings))
    }
}

struct BrotliAllocBudget {
    live_bytes: AtomicUsize,
    peak_bytes: AtomicUsize,
    exceeded: AtomicBool,
    single_limit: usize,
    total_limit: usize,
}

impl BrotliAllocBudget {
    fn new(single_limit: usize, total_limit: usize) -> Arc<Self> {
        Arc::new(Self {
            live_bytes: AtomicUsize::new(0),
            peak_bytes: AtomicUsize::new(0),
            exceeded: AtomicBool::new(false),
            single_limit,
            total_limit,
        })
    }

    fn reserve(&self, bytes: usize) -> bool {
        if bytes > self.single_limit {
            self.exceeded.store(true, Ordering::Release);
            return false;
        }
        let mut current = self.live_bytes.load(Ordering::Acquire);
        loop {
            let Some(next) = current.checked_add(bytes) else {
                self.exceeded.store(true, Ordering::Release);
                return false;
            };
            if next > self.total_limit {
                self.exceeded.store(true, Ordering::Release);
                return false;
            }
            match self.live_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.peak_bytes.fetch_max(next, Ordering::AcqRel);
                    return true;
                }
                Err(observed) => current = observed,
            }
        }
    }

    fn release(&self, bytes: usize) {
        self.live_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }
}

struct BoundedBrotliAlloc<T> {
    inner: StandardAlloc,
    budget: Arc<BrotliAllocBudget>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> BoundedBrotliAlloc<T> {
    fn new(budget: Arc<BrotliAllocBudget>) -> Self {
        Self {
            inner: StandardAlloc::default(),
            budget,
            _marker: PhantomData,
        }
    }
}

impl<T: Clone + Default> Allocator<T> for BoundedBrotliAlloc<T> {
    type AllocatedMemory = <StandardAlloc as Allocator<T>>::AllocatedMemory;

    fn alloc_cell(&mut self, len: usize) -> Self::AllocatedMemory {
        let Some(bytes) = len.checked_mul(std::mem::size_of::<T>()) else {
            self.budget.exceeded.store(true, Ordering::Release);
            return Self::AllocatedMemory::default();
        };
        if bytes == 0 {
            return Self::AllocatedMemory::default();
        }
        if !self.budget.reserve(bytes) {
            return Self::AllocatedMemory::default();
        }
        self.inner.alloc_cell(len)
    }

    fn free_cell(&mut self, data: Self::AllocatedMemory) {
        let bytes = data.slice().len().saturating_mul(std::mem::size_of::<T>());
        if bytes > 0 {
            self.budget.release(bytes);
        }
        self.inner.free_cell(data);
    }
}

struct BrotliStreamDecoder {
    state: BrotliState<
        BoundedBrotliAlloc<u8>,
        BoundedBrotliAlloc<u32>,
        BoundedBrotliAlloc<HuffmanCode>,
    >,
    writer: BoundedVecWriter,
    budget: Arc<BrotliAllocBudget>,
    scratch: Vec<u8>,
    total_out: usize,
    finished: bool,
}

impl BrotliStreamDecoder {
    fn new(limit: usize) -> Self {
        Self::with_memory_limits(
            limit,
            MAX_BROTLI_SINGLE_ALLOC_BYTES,
            MAX_BROTLI_TOTAL_LIVE_BYTES,
        )
    }

    fn with_memory_limits(limit: usize, single_limit: usize, total_limit: usize) -> Self {
        let budget = BrotliAllocBudget::new(single_limit, total_limit);
        let mut state = BrotliState::new(
            BoundedBrotliAlloc::new(Arc::clone(&budget)),
            BoundedBrotliAlloc::new(Arc::clone(&budget)),
            BoundedBrotliAlloc::new(Arc::clone(&budget)),
        );
        // `BrotliState::new` enables large_window (up to 1 GiB) by default; force RFC 7932 <= 16 MiB.
        let accepted =
            state.set_parameter(BrotliDecoderParameter::BROTLI_DECODER_PARAM_LARGE_WINDOW, 0);
        debug_assert!(accepted);
        Self {
            state,
            writer: BoundedVecWriter::new(limit),
            budget,
            scratch: vec![0u8; BROTLI_OUTPUT_SCRATCH_BYTES],
            total_out: 0,
            finished: false,
        }
    }

    fn map_failure(&self) -> BodyReadError {
        if self.budget.exceeded.load(Ordering::Acquire) {
            return BodyReadError::Decode(format!(
                "brotli decoder exceeded {} byte memory limit",
                self.budget.total_limit
            ));
        }
        let code = self.state.error_code;
        match code {
            BrotliDecoderErrorCode::BROTLI_DECODER_ERROR_FORMAT_WINDOW_BITS => {
                BodyReadError::Decode(
                    "brotli response stream window size exceeded 16 MiB limit".to_string(),
                )
            }
            other => BodyReadError::Decode(format!(
                "failed to decompress brotli response body: {other:?}"
            )),
        }
    }

    fn write_chunk(&mut self, chunk: &[u8], limit: usize) -> Result<(), BodyReadError> {
        if chunk.is_empty() {
            return Ok(());
        }
        if self.finished {
            return Err(BodyReadError::Decode(
                "trailing bytes after brotli response body".to_string(),
            ));
        }
        let mut avail_in = chunk.len();
        let mut input_offset = 0usize;
        loop {
            let mut avail_out = self.scratch.len();
            let mut output_offset = 0usize;
            let result = BrotliDecompressStream(
                &mut avail_in,
                &mut input_offset,
                chunk,
                &mut avail_out,
                &mut output_offset,
                &mut self.scratch,
                &mut self.total_out,
                &mut self.state,
            );
            if output_offset > 0
                && (self
                    .writer
                    .write_all(&self.scratch[..output_offset])
                    .is_err()
                    || self.writer.exceeded)
            {
                return Err(BodyReadError::TooLarge { limit_bytes: limit });
            }
            match result {
                BrotliResult::NeedsMoreInput => break,
                BrotliResult::NeedsMoreOutput => continue,
                BrotliResult::ResultSuccess => {
                    self.finished = true;
                    if avail_in > 0 {
                        return Err(BodyReadError::Decode(
                            "trailing bytes after brotli response body".to_string(),
                        ));
                    }
                    break;
                }
                BrotliResult::ResultFailure => return Err(self.map_failure()),
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>, BodyReadError> {
        if self.finished {
            return Ok(self.writer.buf);
        }
        let limit = self.writer.limit;
        loop {
            let mut avail_in = 0usize;
            let mut input_offset = 0usize;
            let mut avail_out = self.scratch.len();
            let mut output_offset = 0usize;
            let result = BrotliDecompressStream(
                &mut avail_in,
                &mut input_offset,
                &[],
                &mut avail_out,
                &mut output_offset,
                &mut self.scratch,
                &mut self.total_out,
                &mut self.state,
            );
            if output_offset > 0
                && (self
                    .writer
                    .write_all(&self.scratch[..output_offset])
                    .is_err()
                    || self.writer.exceeded)
            {
                return Err(BodyReadError::TooLarge { limit_bytes: limit });
            }
            match result {
                BrotliResult::ResultSuccess => return Ok(self.writer.buf),
                BrotliResult::NeedsMoreOutput => continue,
                BrotliResult::NeedsMoreInput => {
                    return Err(BodyReadError::Decode(
                        "truncated brotli response body".to_string(),
                    ));
                }
                BrotliResult::ResultFailure => return Err(self.map_failure()),
            }
        }
    }
}

fn check_zstd_frame_header_window(input: &[u8]) -> Result<(), BodyReadError> {
    if input.len() < 5 {
        return Ok(());
    }
    let magic = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
    if magic != ZSTD_MAGIC {
        return Ok(());
    }
    let desc = input[4];
    let single_segment = ((desc >> 5) & 0x1) != 0;
    let fcs_flag = desc >> 6;
    let fcs_len = match (fcs_flag, single_segment) {
        (0, false) => 0usize,
        (0, true) => 1,
        (1, _) => 2,
        (2, _) => 4,
        (3, _) => 8,
        _ => unreachable!(),
    };
    let dict_id_len = match desc & 0x3 {
        0 => 0usize,
        1 => 1,
        2 => 2,
        3 => 4,
        _ => unreachable!(),
    };
    let window_size = if single_segment {
        let fcs_offset = 5 + dict_id_len;
        if input.len() < fcs_offset + fcs_len {
            return Ok(());
        }
        let mut fcs = 0u64;
        for (i, &b) in input[fcs_offset..fcs_offset + fcs_len].iter().enumerate() {
            fcs |= u64::from(b) << (8 * i);
        }
        if fcs_len == 2 {
            fcs = fcs.saturating_add(256);
        }
        fcs
    } else {
        if input.len() < 6 {
            return Ok(());
        }
        let wd = input[5];
        let exp = u64::from(wd >> 3);
        let mantissa = u64::from(wd & 0x7);
        let window_base = 1u64 << (10 + exp);
        window_base.saturating_add((window_base / 8).saturating_mul(mantissa))
    };
    if window_size > MAX_ZSTD_WINDOW_BYTES {
        return Err(BodyReadError::Decode(
            "zstd response stream window size exceeded 8 MiB limit".to_string(),
        ));
    }
    Ok(())
}

struct ZstdStreamDecoder {
    pending: Vec<u8>,
    limit: usize,
    wire_cap: usize,
    header_checked: bool,
}

impl ZstdStreamDecoder {
    fn new(limit: usize) -> Self {
        Self {
            pending: Vec::new(),
            limit,
            wire_cap: wire_size_cap(limit),
            header_checked: false,
        }
    }

    fn write_chunk(&mut self, chunk: &[u8], limit: usize) -> Result<(), BodyReadError> {
        if chunk.is_empty() {
            return Ok(());
        }
        if chunk.len() > self.wire_cap.saturating_sub(self.pending.len()) {
            return Err(BodyReadError::TooLarge { limit_bytes: limit });
        }
        self.pending.extend_from_slice(chunk);
        if !self.header_checked && self.pending.len() >= 6 {
            check_zstd_frame_header_window(&self.pending)?;
            if self.pending.len() >= 18 {
                self.header_checked = true;
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>, BodyReadError> {
        if self.pending.is_empty() {
            return Ok(Vec::new());
        }
        // Reject oversized windows before touching `FrameDecoder` allocation paths.
        check_zstd_frame_header_window(&self.pending)?;

        let mut decoder = FrameDecoder::new();
        decoder.set_max_window_size(MAX_ZSTD_WINDOW_BYTES);
        let mut writer = BoundedVecWriter::new(self.limit);
        let mut cursor = io::Cursor::new(self.pending.as_slice());
        let total_len = self.pending.len() as u64;
        let mut frames = 0usize;

        while cursor.position() < total_len {
            crate::work::checkpoint().map_err(worker_error)?;
            frames += 1;
            if frames > MAX_ZSTD_FRAMES {
                return Err(BodyReadError::Decode(format!(
                    "zstd response stream exceeded {MAX_ZSTD_FRAMES} concatenated frames"
                )));
            }
            match decoder.init(&mut cursor) {
                Ok(()) => {}
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                    length,
                    ..
                })) => {
                    let next_pos = cursor.position().saturating_add(u64::from(length));
                    if next_pos > total_len {
                        return Err(BodyReadError::Decode(
                            "truncated skippable zstd frame".to_string(),
                        ));
                    }
                    cursor.set_position(next_pos);
                    continue;
                }
                Err(FrameDecoderError::WindowSizeTooBig { .. }) => {
                    return Err(BodyReadError::Decode(
                        "zstd response stream window size exceeded 8 MiB limit".to_string(),
                    ));
                }
                Err(FrameDecoderError::DictNotProvided { dict_id }) => {
                    return Err(BodyReadError::Decode(format!(
                        "zstd response stream requires unsupported dictionary id {dict_id}"
                    )));
                }
                Err(err) => {
                    return Err(BodyReadError::Decode(format!(
                        "failed to decode zstd frame header: {err}"
                    )));
                }
            }

            // Decode one block (<= 128 KiB) at a time and drain immediately so `RingBuffer`
            // never grows beyond `window_size + SLACK` (8 MiB + 256 KiB + 1 B) and bombs abort
            // on the first block crossing `self.limit`.
            while !decoder.is_finished() {
                crate::work::checkpoint().map_err(worker_error)?;
                decoder
                    .decode_blocks(&mut cursor, BlockDecodingStrategy::UptoBlocks(1))
                    .map_err(|err| {
                        BodyReadError::Decode(format!(
                            "failed to decompress zstd response body: {err}"
                        ))
                    })?;
                if decoder.collect_to_writer(&mut writer).is_err() {
                    if writer.exceeded {
                        return Err(BodyReadError::TooLarge {
                            limit_bytes: self.limit,
                        });
                    }
                    return Err(BodyReadError::Decode(
                        "failed to drain zstd response body".to_string(),
                    ));
                }
            }
            if decoder.collect_to_writer(&mut writer).is_err() {
                if writer.exceeded {
                    return Err(BodyReadError::TooLarge {
                        limit_bytes: self.limit,
                    });
                }
                return Err(BodyReadError::Decode(
                    "failed to finalize zstd response body".to_string(),
                ));
            }
            if let Some(expected) = decoder.get_checksum_from_data() {
                if decoder.get_calculated_checksum() != Some(expected) {
                    return Err(BodyReadError::Decode(
                        "zstd response body checksum mismatch".to_string(),
                    ));
                }
            }
        }
        Ok(writer.buf)
    }
}

fn wire_size_cap(limit: usize) -> usize {
    limit
        .saturating_add(limit / 16)
        .max(limit.saturating_add(64 * 1024))
}

fn looks_like_zlib_header(b0: u8, b1: u8) -> bool {
    (b0 & 0x0F) == 8 && (b0 >> 4) <= 7 && (((u16::from(b0) << 8) | u16::from(b1)) % 31 == 0)
}

enum StreamingDecoder {
    Gzip(MultiGzDecoder<BoundedVecWriter>),
    DeflatePending { pending: Vec<u8>, limit: usize },
    Zlib(ZlibDecoder<BoundedVecWriter>),
    RawDeflate(DeflateDecoder<BoundedVecWriter>),
    Brotli(Box<BrotliStreamDecoder>),
    Zstd(Box<ZstdStreamDecoder>),
}

impl StreamingDecoder {
    fn new(encoding: ContentEncoding, limit: usize) -> Self {
        match encoding {
            ContentEncoding::Gzip => Self::Gzip(MultiGzDecoder::new(BoundedVecWriter::new(limit))),
            ContentEncoding::Deflate => Self::DeflatePending {
                pending: Vec::with_capacity(2),
                limit,
            },
            ContentEncoding::Brotli => Self::Brotli(Box::new(BrotliStreamDecoder::new(limit))),
            ContentEncoding::Zstd => Self::Zstd(Box::new(ZstdStreamDecoder::new(limit))),
        }
    }

    fn write_chunk(&mut self, chunk: &[u8], limit: usize) -> Result<(), BodyReadError> {
        if chunk.is_empty() {
            return Ok(());
        }
        if let Self::Brotli(d) = self {
            return d.write_chunk(chunk, limit);
        }
        if let Self::Zstd(d) = self {
            return d.write_chunk(chunk, limit);
        }
        if let Self::DeflatePending {
            pending,
            limit: def_limit,
        } = self
        {
            let needed = 2usize.saturating_sub(pending.len());
            let take = needed.min(chunk.len());
            pending.extend_from_slice(&chunk[..take]);
            if pending.len() < 2 {
                return Ok(());
            }
            let prefix = std::mem::take(pending);
            let inner_limit = *def_limit;
            let rest = &chunk[take..];
            *self = if looks_like_zlib_header(prefix[0], prefix[1]) {
                Self::Zlib(ZlibDecoder::new(BoundedVecWriter::new(inner_limit)))
            } else {
                Self::RawDeflate(DeflateDecoder::new(BoundedVecWriter::new(inner_limit)))
            };
            self.write_chunk(&prefix, limit)?;
            return self.write_chunk(rest, limit);
        }

        let res = match self {
            Self::Gzip(d) => d.write_all(chunk),
            Self::Zlib(d) => d.write_all(chunk),
            Self::RawDeflate(d) => d.write_all(chunk),
            Self::DeflatePending { .. } | Self::Brotli(_) | Self::Zstd(_) => unreachable!(),
        };
        if let Err(err) = res {
            if self.inner_exceeded() {
                return Err(BodyReadError::TooLarge { limit_bytes: limit });
            }
            return Err(BodyReadError::Decode(format!(
                "failed to decompress HTTP response body: {err}"
            )));
        }
        Ok(())
    }

    fn inner_exceeded(&self) -> bool {
        match self {
            Self::Gzip(d) => d.get_ref().exceeded,
            Self::Zlib(d) => d.get_ref().exceeded,
            Self::RawDeflate(d) => d.get_ref().exceeded,
            Self::Brotli(d) => d.writer.exceeded,
            Self::Zstd(_) | Self::DeflatePending { .. } => false,
        }
    }

    fn finish_stream_decoder<D>(
        decoder: &mut D,
        try_finish: impl FnOnce(&mut D) -> io::Result<()>,
        exceeded: impl Fn(&D) -> bool,
        label: &str,
        limit: usize,
    ) -> Result<(), BodyReadError> {
        if let Err(err) = try_finish(decoder) {
            if exceeded(decoder) {
                return Err(BodyReadError::TooLarge { limit_bytes: limit });
            }
            return Err(BodyReadError::Decode(format!(
                "failed to finalize {label} response body: {err}"
            )));
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>, BodyReadError> {
        match self {
            Self::Brotli(d) => d.finish(),
            Self::Zstd(d) => d.finish(),
            Self::Gzip(mut d) => {
                let limit = d.get_ref().limit;
                Self::finish_stream_decoder(
                    &mut d,
                    |d| d.try_finish(),
                    |d| d.get_ref().exceeded,
                    "gzip",
                    limit,
                )?;
                d.finish().map(|w| w.buf).map_err(|err| {
                    BodyReadError::Decode(format!("failed to finalize gzip response body: {err}"))
                })
            }
            Self::DeflatePending { pending, limit } => {
                if pending.is_empty() {
                    return Ok(Vec::new());
                }
                let mut d = DeflateDecoder::new(BoundedVecWriter::new(limit));
                if let Err(err) = d.write_all(&pending).and_then(|()| d.try_finish()) {
                    if d.get_ref().exceeded {
                        return Err(BodyReadError::TooLarge { limit_bytes: limit });
                    }
                    return Err(BodyReadError::Decode(format!(
                        "failed to decompress deflate response body: {err}"
                    )));
                }
                d.finish().map(|w| w.buf).map_err(|err| {
                    BodyReadError::Decode(format!(
                        "failed to finalize deflate response body: {err}"
                    ))
                })
            }
            Self::Zlib(mut d) => {
                let limit = d.get_ref().limit;
                Self::finish_stream_decoder(
                    &mut d,
                    |d| d.try_finish(),
                    |d| d.get_ref().exceeded,
                    "zlib deflate",
                    limit,
                )?;
                d.finish().map(|w| w.buf).map_err(|err| {
                    BodyReadError::Decode(format!(
                        "failed to finalize zlib deflate response body: {err}"
                    ))
                })
            }
            Self::RawDeflate(mut d) => {
                let limit = d.get_ref().limit;
                Self::finish_stream_decoder(
                    &mut d,
                    |d| d.try_finish(),
                    |d| d.get_ref().exceeded,
                    "raw deflate",
                    limit,
                )?;
                d.finish().map(|w| w.buf).map_err(|err| {
                    BodyReadError::Decode(format!(
                        "failed to finalize raw deflate response body: {err}"
                    ))
                })
            }
        }
    }
}

fn decode_single_layer(
    input: &[u8],
    encoding: ContentEncoding,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let mut decoder = StreamingDecoder::new(encoding, limit);
    for chunk in input.chunks(16 * 1024) {
        crate::work::checkpoint().map_err(worker_error)?;
        decoder.write_chunk(chunk, limit)?;
    }
    decoder.finish()
}

fn worker_error(error: io::Error) -> BodyReadError {
    let message = if error.kind() == io::ErrorKind::Interrupted {
        "HTTP decompression cancelled"
    } else {
        "HTTP decompression worker unavailable"
    };
    BodyReadError::Transport(Http1Error::Io(message.into()))
}

#[cfg(test)]
tokio::task_local! {
    // Paired loopback control with the same framing, limits and decoder.
    pub(super) static INLINE_DECODE: ();
}

async fn decode_on_cpu<T: Send + 'static>(
    deadline: tokio::time::Instant,
    job: impl FnOnce() -> Result<T, BodyReadError> + Send + 'static,
) -> Result<T, BodyReadError> {
    #[cfg(test)]
    if INLINE_DECODE.try_with(|()| ()).is_ok() {
        return job();
    }

    let timeout = || BodyReadError::Transport(Http1Error::Timeout("request timed out".into()));
    if deadline <= tokio::time::Instant::now() {
        return Err(timeout());
    }
    let run = async move {
        let slot = crate::work::admit_cpu().await.map_err(worker_error)?;
        // Admission and expiry can become ready on the same runtime turn.
        if deadline <= tokio::time::Instant::now() {
            return Err(timeout());
        }
        // A timed-out daemon request can leave a decoder in flight. Its
        // response bytes stay reserved until the worker discards its result.
        let capacity = super::daemon_body_capacity();
        slot.run(move || (job(), capacity))
            .await
            .map_err(worker_error)
    };
    let (result, _capacity) = tokio::time::timeout_at(deadline, run)
        .await
        .map_err(|_| timeout())??;
    if deadline <= tokio::time::Instant::now() {
        return Err(timeout());
    }
    result
}

/// Reads an `Http1Response` body while streaming bounded `Content-Encoding` decompression
/// (`gzip`, `deflate`, and stacked combinations) directly into a `limit`-capped buffer.
pub(crate) async fn read_http1_body_bounded(
    resp: &mut Http1Response,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if matches!(resp.status().as_u16(), 204 | 304) {
        return Ok(Vec::new());
    }
    let encodings = parse_content_encodings(resp.headers())?;

    let Some(mut layers) = encodings else {
        let mut body = Vec::new();
        loop {
            match resp
                .append_chunk_into(&mut body, limit)
                .await
                .map_err(BodyReadError::Transport)?
            {
                super::http1::AppendChunkStatus::Appended => {}
                super::http1::AppendChunkStatus::Eof => return Ok(body),
                super::http1::AppendChunkStatus::TooLarge => {
                    return Err(BodyReadError::TooLarge { limit_bytes: limit });
                }
            }
        }
    };
    let mut scratch = Vec::with_capacity(16 * 1024);

    // RFC 9110 §8.4: decode in reverse order of application.
    // Stream wire chunks directly through the outermost decoder so decompression bombs abort
    // immediately without buffering the compressed payload or allocating past `limit`.
    let outermost = layers.pop().expect("non-empty encoding layers");
    let wire_cap = wire_size_cap(limit);
    let mut wire_bytes = 0usize;
    let deadline = resp.body_deadline();
    let mut decoder = None;

    loop {
        let has_bytes = resp
            .read_chunk_into(&mut scratch)
            .await
            .map_err(BodyReadError::Transport)?;
        let framing = resp
            .append_ready_fragments(&mut scratch, wire_cap.saturating_sub(wire_bytes))
            .await;
        wire_bytes = wire_bytes.saturating_add(scratch.len());
        if wire_bytes > wire_cap {
            return Err(BodyReadError::TooLarge { limit_bytes: limit });
        }
        if !has_bytes && wire_bytes == 0 {
            return Ok(Vec::new());
        }
        // Transfer the live state and scratch allocation back and forth.
        // No CPU permit is held while waiting on the next network read.
        let push = move || {
            let mut active = decoder.unwrap_or_else(|| StreamingDecoder::new(outermost, limit));
            active.write_chunk(&scratch, limit)?;
            // Preserve errors from earlier compressed data before reporting
            // a framing failure in a subsequent, already buffered fragment.
            framing.map_err(BodyReadError::Transport)?;
            Ok((active, scratch))
        };
        if !has_bytes || resp.body_complete() {
            return decode_on_cpu(deadline, move || {
                let (active, _) = push()?;
                let mut current = active.finish()?;
                for next in layers.into_iter().rev() {
                    current = decode_single_layer(&current, next, limit)?;
                }
                Ok(current)
            })
            .await;
        }
        let (active, buffer) = decode_on_cpu(deadline, push).await?;
        decoder = Some(active);
        scratch = buffer;
    }
}

fn decode_streaming_chunked(
    input: &[u8],
    encoding: ContentEncoding,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    const CHUNK_PATTERN: [usize; 6] = [1, 1, 2, 7, 19, 64];
    let mut decoder = StreamingDecoder::new(encoding, limit);
    let mut offset = 0usize;
    let mut step = 0usize;
    while offset < input.len() {
        let chunk_len = CHUNK_PATTERN[step % CHUNK_PATTERN.len()].min(input.len() - offset);
        decoder.write_chunk(&input[offset..offset + chunk_len], limit)?;
        offset += chunk_len;
        step += 1;
    }
    decoder.finish()
}

/// Internal fuzz/regression helper decoding stacked `Content-Encoding` layers with strict
/// output caps and streaming-vs-single-shot equivalence assertions.
pub(crate) fn fuzz_decode_layers(layers: &[ContentEncoding], input: &[u8]) {
    const FUZZ_INPUT_CAP: usize = 128 * 1024;
    const FUZZ_OUTPUT_LIMIT: usize = 64 * 1024;

    if layers.is_empty() || layers.len() > MAX_CONTENT_ENCODING_LAYERS {
        return;
    }
    let input = &input[..input.len().min(FUZZ_INPUT_CAP)];
    let mut stack = layers.to_vec();
    let outermost = stack.pop().expect("non-empty encoding layers");

    let single = decode_single_layer(input, outermost, FUZZ_OUTPUT_LIMIT);
    let streamed = decode_streaming_chunked(input, outermost, FUZZ_OUTPUT_LIMIT);

    match (&single, &streamed) {
        (Ok(a), Ok(b)) => {
            assert!(
                a.len() <= FUZZ_OUTPUT_LIMIT,
                "single-shot decoder exceeded output cap: {} > {FUZZ_OUTPUT_LIMIT}",
                a.len()
            );
            assert_eq!(
                a, b,
                "StreamingDecoder chunked output diverged from decode_single_layer"
            );
        }
        (
            Err(BodyReadError::TooLarge { limit_bytes: l1 }),
            Err(BodyReadError::TooLarge { limit_bytes: l2 }),
        ) => {
            assert_eq!(*l1, FUZZ_OUTPUT_LIMIT);
            assert_eq!(*l2, FUZZ_OUTPUT_LIMIT);
        }
        (Err(BodyReadError::Decode(_)), Err(BodyReadError::Decode(_))) => {}
        (lhs, rhs) => {
            panic!(
                "StreamingDecoder outcome diverged from decode_single_layer for {outermost:?}: single={lhs:?}, streamed={rhs:?}"
            );
        }
    }

    if let Ok(mut current) = single {
        while let Some(next_layer) = stack.pop() {
            match decode_single_layer(&current, next_layer, FUZZ_OUTPUT_LIMIT) {
                Ok(decoded) => {
                    assert!(
                        decoded.len() <= FUZZ_OUTPUT_LIMIT,
                        "stacked decoder exceeded output cap: {} > {FUZZ_OUTPUT_LIMIT}",
                        decoded.len()
                    );
                    current = decoded;
                }
                Err(BodyReadError::TooLarge { limit_bytes }) => {
                    assert_eq!(limit_bytes, FUZZ_OUTPUT_LIMIT);
                    break;
                }
                Err(_) => break,
            }
        }
    }
}

/// Fuzz/regression entry point exercising `StreamingDecoder`, `decode_single_layer`, and
/// `parse_content_encodings` across `gzip`, `deflate`, `br`, and `zstd` with strict output
/// and layer-depth bounds (W6b / prerequisite to W4).
#[doc(hidden)]
pub fn fuzz_decode_encoding(data: &[u8]) {
    use super::http1::header::HeaderValue;
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
    use flate2::Compression;

    const FUZZ_INPUT_CAP: usize = 128 * 1024;
    let bounded = &data[..data.len().min(FUZZ_INPUT_CAP)];

    // 1. Fuzz Content-Encoding header parsing + fail-closed checks for unsupported / stacked layers.
    if let Some(hdr_line) = bounded.split(|&b| b == b'\n').next() {
        let trimmed = hdr_line.strip_suffix(b"\r").unwrap_or(hdr_line);
        if let Ok(val) = HeaderValue::from_bytes(trimmed) {
            let mut headers = HeaderMap::new();
            headers.append(CONTENT_ENCODING, val);
            if let Ok(Some(layers)) = parse_content_encodings(&headers) {
                assert!(
                    layers.len() <= MAX_CONTENT_ENCODING_LAYERS,
                    "parsed layer count exceeded MAX_CONTENT_ENCODING_LAYERS"
                );
                assert!(
                    layers.iter().filter(|e| e.is_heavy_window()).count()
                        <= MAX_HEAVY_CONTENT_ENCODING_LAYERS,
                    "parsed heavy window layer count exceeded {MAX_HEAVY_CONTENT_ENCODING_LAYERS}"
                );
            }
        }
    }
    for unsupported in ["lzma", "gzip, lzma", "br, compress-x"] {
        let mut headers = HeaderMap::new();
        headers.append(CONTENT_ENCODING, HeaderValue::from_static(unsupported));
        assert!(
            matches!(
                parse_content_encodings(&headers),
                Err(BodyReadError::UnsupportedEncoding(_))
            ),
            "unsupported encoding {unsupported:?} must fail closed"
        );
    }
    for too_heavy in [
        "br, br",
        "br, gzip, br",
        "br, zstd",
        "zstd, br",
        "zstd, zstd",
    ] {
        let mut headers = HeaderMap::new();
        headers.append(CONTENT_ENCODING, HeaderValue::from_static(too_heavy));
        assert!(
            matches!(
                parse_content_encodings(&headers),
                Err(BodyReadError::Decode(_))
            ),
            "stacked heavy encoding {too_heavy:?} must fail closed"
        );
    }
    let mut too_many = HeaderMap::new();
    too_many.append(
        CONTENT_ENCODING,
        HeaderValue::from_static("gzip, deflate, gzip, deflate, gzip"),
    );
    assert!(
        matches!(
            parse_content_encodings(&too_many),
            Err(BodyReadError::Decode(_))
        ),
        "more than {MAX_CONTENT_ENCODING_LAYERS} stacked encoding layers must fail closed"
    );

    // 2. Fuzz raw untrusted bytes through gzip, deflate, brotli, zstd, and stacked decoders.
    fuzz_decode_layers(&[ContentEncoding::Gzip], bounded);
    fuzz_decode_layers(&[ContentEncoding::Deflate], bounded);
    fuzz_decode_layers(&[ContentEncoding::Brotli], bounded);
    fuzz_decode_layers(&[ContentEncoding::Zstd], bounded);
    fuzz_decode_layers(&[ContentEncoding::Gzip, ContentEncoding::Deflate], bounded);
    fuzz_decode_layers(&[ContentEncoding::Gzip, ContentEncoding::Brotli], bounded);
    fuzz_decode_layers(&[ContentEncoding::Gzip, ContentEncoding::Zstd], bounded);

    // 3. Round-trip and exact limit-minus-one bomb enforcement on a bounded slice of `data`.
    let sample = &bounded[..bounded.len().min(4096)];
    let mut gz_enc = GzEncoder::new(Vec::new(), Compression::fast());
    if gz_enc.write_all(sample).is_ok() {
        if let Ok(gz_bytes) = gz_enc.finish() {
            let decoded = decode_streaming_chunked(&gz_bytes, ContentEncoding::Gzip, sample.len())
                .expect("valid gzip must round-trip at exact limit");
            assert_eq!(decoded.as_slice(), sample);
            if !sample.is_empty() {
                let err =
                    decode_streaming_chunked(&gz_bytes, ContentEncoding::Gzip, sample.len() - 1)
                        .unwrap_err();
                assert!(matches!(
                    err,
                    BodyReadError::TooLarge { limit_bytes } if limit_bytes == sample.len() - 1
                ));
            }
        }
    }

    let mut zl_enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    if zl_enc.write_all(sample).is_ok() {
        if let Ok(zl_bytes) = zl_enc.finish() {
            let decoded =
                decode_streaming_chunked(&zl_bytes, ContentEncoding::Deflate, sample.len())
                    .expect("valid zlib deflate must round-trip at exact limit");
            assert_eq!(decoded.as_slice(), sample);
            if !sample.is_empty() {
                let err =
                    decode_streaming_chunked(&zl_bytes, ContentEncoding::Deflate, sample.len() - 1)
                        .unwrap_err();
                assert!(matches!(
                    err,
                    BodyReadError::TooLarge { limit_bytes } if limit_bytes == sample.len() - 1
                ));
            }
        }
    }

    let mut raw_enc = DeflateEncoder::new(Vec::new(), Compression::fast());
    if raw_enc.write_all(sample).is_ok() {
        if let Ok(raw_bytes) = raw_enc.finish() {
            // Only assert raw-deflate round-trip when its first 2 bytes do not mimic a valid
            // RFC 1950 zlib header (in which case StreamingDecoder intentionally sniffs zlib).
            let sniffs_zlib =
                raw_bytes.len() >= 2 && looks_like_zlib_header(raw_bytes[0], raw_bytes[1]);
            if !sniffs_zlib {
                let decoded =
                    decode_streaming_chunked(&raw_bytes, ContentEncoding::Deflate, sample.len())
                        .expect("valid raw deflate must round-trip at exact limit");
                assert_eq!(decoded.as_slice(), sample);
            }
        }
    }

    // 4. Deterministic zstd bomb & oversized-window regression checks inside fuzz harness.
    let zstd_valid = encode_zstd_raw_frame(sample);
    let zstd_decoded = decode_streaming_chunked(&zstd_valid, ContentEncoding::Zstd, sample.len())
        .expect("valid zstd raw frame must round-trip at exact limit");
    assert_eq!(zstd_decoded.as_slice(), sample);
    if !sample.is_empty() {
        let err = decode_streaming_chunked(&zstd_valid, ContentEncoding::Zstd, sample.len() - 1)
            .unwrap_err();
        assert!(matches!(
            err,
            BodyReadError::TooLarge { limit_bytes } if limit_bytes == sample.len() - 1
        ));
    }
    let zstd_bomb = encode_zstd_rle_bomb(16, 0x40); // 16 * 128 KiB = 2 MiB from ~70 bytes
    assert!(matches!(
        decode_streaming_chunked(&zstd_bomb, ContentEncoding::Zstd, 4096),
        Err(BodyReadError::TooLarge { limit_bytes: 4096 })
    ));
    let zstd_16m_window = encode_zstd_rle_bomb(1, 0x70); // 16 MiB window > 8 MiB RFC 9659 §3 cap
    assert!(matches!(
        decode_streaming_chunked(&zstd_16m_window, ContentEncoding::Zstd, 1024 * 1024),
        Err(BodyReadError::Decode(_))
    ));
}

fn encode_zstd_raw_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 16);
    out.extend_from_slice(&ZSTD_MAGIC.to_le_bytes());
    out.push(0x00); // not single-segment, no checksum, no dict, no FCS
    out.push(0x00); // window descriptor: 1 KiB
    if payload.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00]); // last=1, raw=0, size=0
        return out;
    }
    let chunks: Vec<&[u8]> = payload.chunks(128 * 1024).collect();
    for (idx, chunk) in chunks.iter().enumerate() {
        let last = u32::from(idx + 1 == chunks.len());
        let hdr = ((chunk.len() as u32) << 3) | last; // block_type = 0 (raw)
        out.extend_from_slice(&hdr.to_le_bytes()[..3]);
        out.extend_from_slice(chunk);
    }
    out
}

fn encode_zstd_rle_bomb(blocks_128k: usize, window_descriptor: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + blocks_128k * 4);
    out.extend_from_slice(&ZSTD_MAGIC.to_le_bytes());
    out.push(0x00); // not single-segment, no checksum, no dict, no FCS
    out.push(window_descriptor);
    for idx in 0..blocks_128k {
        let last = u32::from(idx + 1 == blocks_128k);
        let hdr = ((128u32 * 1024) << 3) | (1 << 1) | last; // block_type = 1 (RLE)
        out.extend_from_slice(&hdr.to_le_bytes()[..3]);
        out.push(b'A');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::http1::header::HeaderValue;
    use super::*;
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
    use flate2::Compression;

    #[tokio::test(flavor = "current_thread")]
    async fn decoder_deadline_does_not_return_daemon_bytes_from_a_live_worker() {
        use std::time::Duration;
        use tokio::sync::{oneshot, Semaphore};
        use tokio::time::{timeout, Instant};

        let bytes = Arc::new(Semaphore::new(1024));
        let charge = Arc::new(bytes.clone().acquire_many_owned(1024).await.unwrap());
        let (start, started) = oneshot::channel();
        let (stop, release) = std::sync::mpsc::channel();
        let (exited, done) = oneshot::channel();
        let watchdog = Duration::from_secs(5);
        let job = decode_on_cpu(Instant::now() + watchdog, move || {
            start.send(std::thread::current().id()).unwrap();
            release.recv_timeout(watchdog).unwrap();
            // An output writer must not return a retryable Interrupted to write_all.
            let mut writer = BoundedVecWriter::new(32);
            let err = writer.write(b"abandoned output").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other);
            assert!(writer.buf.is_empty());
            exited.send(()).unwrap();
            Ok(())
        });
        let task = tokio::spawn(crate::transport::DAEMON_BODY_CAPACITY.scope(Some(charge), job));
        assert_ne!(
            timeout(watchdog, started).await.unwrap().unwrap(),
            std::thread::current().id()
        );
        // Advance the request clock while a blocking operation is still live.
        tokio::time::pause();
        tokio::time::advance(watchdog + Duration::from_secs(1)).await;
        let error = task.await.unwrap().unwrap_err();
        tokio::time::resume();
        assert!(matches!(
            error,
            BodyReadError::Transport(Http1Error::Timeout(_))
        ));
        assert_eq!(bytes.available_permits(), 0);
        let start = std::time::Instant::now();
        stop.send(()).unwrap();
        timeout(watchdog, done).await.unwrap().unwrap();
        let _returned = timeout(watchdog, bytes.acquire_many(1024))
            .await
            .unwrap()
            .unwrap();
        eprintln!(
            "decoder returned reserved bytes {:?} after release",
            start.elapsed()
        );
    }

    #[test]
    fn decodes_multi_member_gzip_zlib_and_raw_deflate() {
        // 1. Concatenated multi-member gzip
        let mut gz1 = GzEncoder::new(Vec::new(), Compression::default());
        gz1.write_all(b"hello ").unwrap();
        let mut multi_gz = gz1.finish().unwrap();
        let mut gz2 = GzEncoder::new(Vec::new(), Compression::default());
        gz2.write_all(b"world").unwrap();
        multi_gz.extend_from_slice(&gz2.finish().unwrap());
        assert_eq!(
            decode_single_layer(&multi_gz, ContentEncoding::Gzip, 64).unwrap(),
            b"hello world"
        );

        // 2. Zlib-wrapped deflate
        let mut zl = ZlibEncoder::new(Vec::new(), Compression::default());
        zl.write_all(b"zlib deflate payload").unwrap();
        let zl_bytes = zl.finish().unwrap();
        assert_eq!(
            decode_single_layer(&zl_bytes, ContentEncoding::Deflate, 64).unwrap(),
            b"zlib deflate payload"
        );

        // 3. Raw RFC 1951 deflate (no 2-byte zlib header)
        let mut raw = DeflateEncoder::new(Vec::new(), Compression::default());
        raw.write_all(b"raw deflate payload").unwrap();
        let raw_bytes = raw.finish().unwrap();
        assert_eq!(
            decode_single_layer(&raw_bytes, ContentEncoding::Deflate, 64).unwrap(),
            b"raw deflate payload"
        );
    }

    #[test]
    fn aborts_gzip_bomb_strictly_at_limit() {
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&vec![b'A'; 100_000]).unwrap();
        let compressed = enc.finish().unwrap();
        assert!(compressed.len() < 1024);

        let err = decode_single_layer(&compressed, ContentEncoding::Gzip, 4096).unwrap_err();
        assert!(matches!(err, BodyReadError::TooLarge { limit_bytes: 4096 }));

        // Also pin boundary overflow occurring during final flush (`try_finish`).
        let mut exact_plus_one = GzEncoder::new(Vec::new(), Compression::default());
        exact_plus_one.write_all(&vec![b'B'; 4097]).unwrap();
        let boundary = exact_plus_one.finish().unwrap();
        let err2 = decode_single_layer(&boundary, ContentEncoding::Gzip, 4096).unwrap_err();
        assert!(matches!(
            err2,
            BodyReadError::TooLarge { limit_bytes: 4096 }
        ));
    }

    #[test]
    fn parses_content_encoding_headers_and_caps_stack_depth() {
        let mut headers = HeaderMap::new();
        headers.append(CONTENT_ENCODING, HeaderValue::from_static("gzip, deflate"));
        assert_eq!(
            parse_content_encodings(&headers).unwrap(),
            Some(vec![ContentEncoding::Gzip, ContentEncoding::Deflate])
        );

        let mut zstd_enc = HeaderMap::new();
        zstd_enc.append(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        assert_eq!(
            parse_content_encodings(&zstd_enc).unwrap(),
            Some(vec![ContentEncoding::Zstd])
        );

        let mut unknown = HeaderMap::new();
        unknown.append(CONTENT_ENCODING, HeaderValue::from_static("lzma"));
        assert!(matches!(
            parse_content_encodings(&unknown),
            Err(BodyReadError::UnsupportedEncoding(_))
        ));

        let mut brotli = HeaderMap::new();
        brotli.append(CONTENT_ENCODING, HeaderValue::from_static("br"));
        assert_eq!(
            parse_content_encodings(&brotli).unwrap(),
            Some(vec![ContentEncoding::Brotli])
        );

        let mut stacked_ok = HeaderMap::new();
        stacked_ok.append(CONTENT_ENCODING, HeaderValue::from_static("gzip, br"));
        assert_eq!(
            parse_content_encodings(&stacked_ok).unwrap(),
            Some(vec![ContentEncoding::Gzip, ContentEncoding::Brotli])
        );

        let mut stacked_zstd_ok = HeaderMap::new();
        stacked_zstd_ok.append(CONTENT_ENCODING, HeaderValue::from_static("gzip, zstd"));
        assert_eq!(
            parse_content_encodings(&stacked_zstd_ok).unwrap(),
            Some(vec![ContentEncoding::Gzip, ContentEncoding::Zstd])
        );

        for heavy_stack in ["br, br", "br, zstd", "zstd, br", "zstd, zstd"] {
            let mut stacked_heavy = HeaderMap::new();
            stacked_heavy.append(CONTENT_ENCODING, HeaderValue::from_static(heavy_stack));
            assert!(matches!(
                parse_content_encodings(&stacked_heavy),
                Err(BodyReadError::Decode(_))
            ));
        }

        let mut too_deep = HeaderMap::new();
        too_deep.append(
            CONTENT_ENCODING,
            HeaderValue::from_static("gzip, gzip, gzip, gzip, gzip"),
        );
        assert!(matches!(
            parse_content_encodings(&too_deep),
            Err(BodyReadError::Decode(_))
        ));
    }

    #[test]
    fn rejects_corrupt_streams_and_accepts_empty_encoded_body() {
        assert_eq!(
            decode_single_layer(&[], ContentEncoding::Gzip, 64).unwrap(),
            Vec::<u8>::new()
        );
        assert!(matches!(
            decode_single_layer(b"not-a-gzip-stream", ContentEncoding::Gzip, 64),
            Err(BodyReadError::Decode(_))
        ));
        assert!(matches!(
            decode_single_layer(b"\xff\xff\xff\xff", ContentEncoding::Deflate, 64),
            Err(BodyReadError::Decode(_))
        ));
    }

    #[test]
    fn fuzz_decode_encoding_replays_tracked_regression_seeds_and_bounds_bombs() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fuzz_regressions/fuzz_encoding");
        let mut seeds: Vec<_> = std::fs::read_dir(&dir)
            .expect("tracked fuzz_encoding regression seed directory must exist")
            .map(|entry| entry.expect("dir entry").path())
            .filter(|path| path.is_file())
            .collect();
        seeds.sort();
        assert!(
            !seeds.is_empty(),
            "tracked fuzz_encoding regression seed directory must not be empty"
        );
        for seed in seeds {
            let bytes = std::fs::read(&seed).expect("read regression seed");
            fuzz_decode_encoding(&bytes);
        }
    }

    #[test]
    fn decodes_brotli_streaming_and_enforces_output_window_and_memory_caps() {
        let seed_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fuzz_regressions/fuzz_encoding");
        let valid_br = std::fs::read(seed_dir.join("valid_brotli_hello.bin")).unwrap();
        let bomb_br = std::fs::read(seed_dir.join("brotli_bomb_100k.bin")).unwrap();
        let lw_br = std::fs::read(seed_dir.join("brotli_large_window_25.bin")).unwrap();
        let trunc_br = std::fs::read(seed_dir.join("brotli_corrupt_truncated.bin")).unwrap();

        // 1. Valid Brotli round-trips identically single-shot and chunked.
        let expected = b"pleb synthetic brotli regression payload";
        assert_eq!(
            decode_single_layer(&valid_br, ContentEncoding::Brotli, 1024).unwrap(),
            expected
        );
        assert_eq!(
            decode_streaming_chunked(&valid_br, ContentEncoding::Brotli, 1024).unwrap(),
            expected
        );

        // 2. Trailing bytes after Brotli stream EOF fail closed.
        let mut with_trailing = valid_br.clone();
        with_trailing.extend_from_slice(b"junk");
        assert!(matches!(
            decode_single_layer(&with_trailing, ContentEncoding::Brotli, 1024),
            Err(BodyReadError::Decode(msg)) if msg.contains("trailing")
        ));

        // 3. Truncated Brotli stream fails closed.
        assert!(matches!(
            decode_single_layer(&trunc_br, ContentEncoding::Brotli, 1024),
            Err(BodyReadError::Decode(_))
        ));

        // 4. 100 KiB Brotli bomb (14 bytes on wire) aborts strictly at output cap AND keeps peak
        //    decoder heap well below the 26 MiB ceiling.
        assert!(bomb_br.len() <= 64);
        let err = decode_single_layer(&bomb_br, ContentEncoding::Brotli, 4096).unwrap_err();
        assert!(matches!(err, BodyReadError::TooLarge { limit_bytes: 4096 }));
        let mut d = BrotliStreamDecoder::new(100_000);
        d.write_chunk(&bomb_br, 100_000).unwrap();
        let peak = d.budget.peak_bytes.load(Ordering::Acquire);
        let decoded = d.finish().unwrap();
        assert_eq!(decoded.len(), 100_000);
        assert!(
            peak <= MAX_BROTLI_TOTAL_LIVE_BYTES,
            "brotli peak allocations {peak} exceeded {MAX_BROTLI_TOTAL_LIVE_BYTES}"
        );

        // 5. Large-window Brotli (WBITS=25, > 16 MiB) is rejected pre-allocation.
        let lw_err = decode_single_layer(&lw_br, ContentEncoding::Brotli, 1024 * 1024).unwrap_err();
        assert!(
            matches!(lw_err, BodyReadError::Decode(msg) if msg.contains("16 MiB")),
            "expected 16 MiB window rejection"
        );

        // 6. Tight allocator ceiling fails closed cleanly without panicking.
        let mut capped = BrotliStreamDecoder::with_memory_limits(100_000, 1024, 1024);
        let cap_err = capped
            .write_chunk(&bomb_br, 100_000)
            .and_then(|()| capped.finish())
            .unwrap_err();
        assert!(
            matches!(cap_err, BodyReadError::Decode(msg) if msg.contains("memory limit")),
            "expected allocator ceiling rejection"
        );
    }

    #[test]
    fn decodes_zstd_streaming_and_enforces_8mib_window_bomb_dict_and_checksum_caps() {
        // 1. Valid zstd frame round-trips identically single-shot and chunked (and concatenated).
        let payload = b"pleb synthetic zstd regression payload";
        let valid_zst = encode_zstd_raw_frame(payload);
        assert_eq!(
            decode_single_layer(&valid_zst, ContentEncoding::Zstd, 1024).unwrap(),
            payload
        );
        assert_eq!(
            decode_streaming_chunked(&valid_zst, ContentEncoding::Zstd, 1024).unwrap(),
            payload
        );
        let mut concat = valid_zst.clone();
        concat.extend_from_slice(&encode_zstd_raw_frame(b" + second frame"));
        assert_eq!(
            decode_streaming_chunked(&concat, ContentEncoding::Zstd, 1024).unwrap(),
            b"pleb synthetic zstd regression payload + second frame"
        );

        // 2. Skippable frame followed by valid frame decodes cleanly; truncated skip fails closed.
        let mut with_skip = Vec::new();
        with_skip.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
        with_skip.extend_from_slice(&4u32.to_le_bytes());
        with_skip.extend_from_slice(b"meta");
        with_skip.extend_from_slice(&valid_zst);
        assert_eq!(
            decode_single_layer(&with_skip, ContentEncoding::Zstd, 1024).unwrap(),
            payload
        );
        let mut trunc_skip = Vec::new();
        trunc_skip.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
        trunc_skip.extend_from_slice(&64u32.to_le_bytes());
        trunc_skip.extend_from_slice(b"short");
        assert!(matches!(
            decode_single_layer(&trunc_skip, ContentEncoding::Zstd, 1024),
            Err(BodyReadError::Decode(msg)) if msg.contains("skippable")
        ));

        // 3. Exact 8 MiB window (wd=0x68: 2^(10+13) = 8 MiB) is accepted per RFC 9659 §3.
        let win_8m = encode_zstd_rle_bomb(1, 0x68);
        assert_eq!(
            decode_single_layer(&win_8m, ContentEncoding::Zstd, 256 * 1024)
                .unwrap()
                .len(),
            128 * 1024
        );

        // 4. Oversized windows (> 8 MiB, e.g. wd=0x69 = 9 MiB, wd=0x70 = 16 MiB, wd=0xFF) are
        //    rejected pre-allocation even during chunked streaming before finish().
        for wd in [0x69u8, 0x70, 0xFF] {
            let oversized = encode_zstd_rle_bomb(1, wd);
            let mut dec = ZstdStreamDecoder::new(1024 * 1024);
            let early_err = dec.write_chunk(&oversized[..6], 1024 * 1024).unwrap_err();
            assert!(
                matches!(early_err, BodyReadError::Decode(ref msg) if msg.contains("8 MiB")),
                "wd=0x{wd:02x} must be rejected pre-allocation on header chunk, got {early_err:?}"
            );
            let single_err =
                decode_single_layer(&oversized, ContentEncoding::Zstd, 1024 * 1024).unwrap_err();
            assert!(
                matches!(single_err, BodyReadError::Decode(ref msg) if msg.contains("8 MiB")),
                "wd=0x{wd:02x} must be rejected single-shot, got {single_err:?}"
            );
        }

        // 5. Single-segment frame declaring frame_content_size > 8 MiB is rejected pre-allocation.
        let mut single_seg_huge = Vec::new();
        single_seg_huge.extend_from_slice(&ZSTD_MAGIC.to_le_bytes());
        single_seg_huge.push(0b1010_0000); // fcs_flag=2 (4 B), single_segment=1
        single_seg_huge.extend_from_slice(&((8u32 * 1024 * 1024) + 1).to_le_bytes());
        single_seg_huge.extend_from_slice(&[0x01, 0x00, 0x00]); // empty last raw block
        assert!(matches!(
            decode_single_layer(&single_seg_huge, ContentEncoding::Zstd, 16 * 1024 * 1024),
            Err(BodyReadError::Decode(msg)) if msg.contains("8 MiB")
        ));

        // 6. 16 MiB RLE zstd bomb (518 B on wire) aborts strictly at output limit.
        let bomb_16m = encode_zstd_rle_bomb(128, 0x40);
        assert!(bomb_16m.len() < 1024);
        assert!(matches!(
            decode_streaming_chunked(&bomb_16m, ContentEncoding::Zstd, 4096),
            Err(BodyReadError::TooLarge { limit_bytes: 4096 })
        ));

        // 7. Missing dictionary fails closed cleanly.
        let mut needs_dict = Vec::new();
        needs_dict.extend_from_slice(&ZSTD_MAGIC.to_le_bytes());
        needs_dict.push(0x01); // dict_id_flag=1 (1-byte dict id)
        needs_dict.push(0x00); // 1 KiB window
        needs_dict.push(0x2A); // dict id = 42
        needs_dict.extend_from_slice(&[0x01, 0x00, 0x00]);
        assert!(matches!(
            decode_single_layer(&needs_dict, ContentEncoding::Zstd, 1024),
            Err(BodyReadError::Decode(msg)) if msg.contains("dictionary id 42")
        ));

        // 8. Bad content checksum, trailing garbage, and truncated frames fail closed.
        let mut bad_cksum = Vec::new();
        bad_cksum.extend_from_slice(&ZSTD_MAGIC.to_le_bytes());
        bad_cksum.push(0x04); // content_checksum_flag=1
        bad_cksum.push(0x00); // 1 KiB window
        bad_cksum.extend_from_slice(&[0x01, 0x00, 0x00]); // empty last raw block
        bad_cksum.extend_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        assert!(matches!(
            decode_single_layer(&bad_cksum, ContentEncoding::Zstd, 1024),
            Err(BodyReadError::Decode(msg)) if msg.contains("checksum mismatch")
        ));

        let mut trailing = valid_zst.clone();
        trailing.extend_from_slice(b"junk");
        assert!(matches!(
            decode_single_layer(&trailing, ContentEncoding::Zstd, 1024),
            Err(BodyReadError::Decode(_))
        ));

        let truncated = &valid_zst[..valid_zst.len() - 4];
        assert!(matches!(
            decode_single_layer(truncated, ContentEncoding::Zstd, 1024),
            Err(BodyReadError::Decode(_))
        ));
    }
}
