use super::http1::header::{HeaderMap, CONTENT_ENCODING};
use super::http1::{Http1Error, Http1Response};
use brotli_decompressor::{
    Allocator, BrotliDecoderErrorCode, BrotliDecoderParameter, BrotliDecompressStream,
    BrotliResult, BrotliState, HuffmanCode, SliceWrapper, StandardAlloc,
};
use flate2::write::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentEncoding {
    Gzip,
    Deflate,
    Brotli,
}

impl ContentEncoding {
    const fn is_heavy_window(self) -> bool {
        matches!(self, Self::Brotli)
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
/// Note on `zstd`: intentionally kept fail-closed until a patched `ruzstd >= 0.9.1` (fixing
/// `RUSTSEC-2026-0344` OOM bomb advisory affecting cached `0.8.3`) is evaluated with strict
/// pre-allocation `<= 8 MiB` RFC 9659 §3 window enforcement and measured binary-size delta.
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
            } else {
                return Err(BodyReadError::UnsupportedEncoding(format!(
                    "unsupported Content-Encoding '{trimmed}' (supported: gzip, deflate, br, identity)"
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

fn looks_like_zlib_header(b0: u8, b1: u8) -> bool {
    (b0 & 0x0F) == 8 && (b0 >> 4) <= 7 && (((u16::from(b0) << 8) | u16::from(b1)) % 31 == 0)
}

enum StreamingDecoder {
    Gzip(MultiGzDecoder<BoundedVecWriter>),
    DeflatePending { pending: Vec<u8>, limit: usize },
    Zlib(ZlibDecoder<BoundedVecWriter>),
    RawDeflate(DeflateDecoder<BoundedVecWriter>),
    Brotli(Box<BrotliStreamDecoder>),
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
        }
    }

    fn write_chunk(&mut self, chunk: &[u8], limit: usize) -> Result<(), BodyReadError> {
        if chunk.is_empty() {
            return Ok(());
        }
        if let Self::Brotli(d) = self {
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
            Self::DeflatePending { .. } | Self::Brotli(_) => unreachable!(),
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
            Self::DeflatePending { .. } => false,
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
    decoder.write_chunk(input, limit)?;
    decoder.finish()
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

    let mut scratch = Vec::with_capacity(16 * 1024);
    let Some(mut layers) = encodings else {
        let mut body = Vec::new();
        while resp
            .read_chunk_into(&mut scratch)
            .await
            .map_err(BodyReadError::Transport)?
        {
            if scratch.len() > limit.saturating_sub(body.len()) {
                return Err(BodyReadError::TooLarge { limit_bytes: limit });
            }
            body.extend_from_slice(&scratch);
        }
        return Ok(body);
    };

    // RFC 9110 §8.4: decode in reverse order of application.
    // Stream wire chunks directly through the outermost decoder so decompression bombs abort
    // immediately without buffering the compressed payload or allocating past `limit`.
    let outermost = layers.pop().expect("non-empty encoding layers");
    let wire_cap = limit
        .saturating_add(limit / 16)
        .max(limit.saturating_add(64 * 1024));
    let mut wire_bytes = 0usize;
    let mut decoder = StreamingDecoder::new(outermost, limit);

    while resp
        .read_chunk_into(&mut scratch)
        .await
        .map_err(BodyReadError::Transport)?
    {
        if scratch.is_empty() {
            continue;
        }
        wire_bytes = wire_bytes.saturating_add(scratch.len());
        if wire_bytes > wire_cap {
            return Err(BodyReadError::TooLarge { limit_bytes: limit });
        }
        decoder.write_chunk(&scratch, limit)?;
    }

    if wire_bytes == 0 {
        // Servers frequently emit `Content-Encoding: gzip` on 0-byte 204/304/error bodies.
        return Ok(Vec::new());
    }

    let mut current = decoder.finish()?;
    while let Some(next_layer) = layers.pop() {
        current = decode_single_layer(&current, next_layer, limit)?;
    }
    Ok(current)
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
    for unsupported in ["zstd", "gzip, zstd", "br, zstd"] {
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
    for too_heavy in ["br, br", "br, gzip, br"] {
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

    // 2. Fuzz raw untrusted bytes through gzip, deflate, brotli, and stacked decoders.
    fuzz_decode_layers(&[ContentEncoding::Gzip], bounded);
    fuzz_decode_layers(&[ContentEncoding::Deflate], bounded);
    fuzz_decode_layers(&[ContentEncoding::Brotli], bounded);
    fuzz_decode_layers(&[ContentEncoding::Gzip, ContentEncoding::Deflate], bounded);
    fuzz_decode_layers(&[ContentEncoding::Gzip, ContentEncoding::Brotli], bounded);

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
}

#[cfg(test)]
mod tests {
    use super::super::http1::header::HeaderValue;
    use super::*;
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
    use flate2::Compression;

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

        let mut unknown = HeaderMap::new();
        unknown.append(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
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

        let mut double_br = HeaderMap::new();
        double_br.append(CONTENT_ENCODING, HeaderValue::from_static("br, br"));
        assert!(matches!(
            parse_content_encodings(&double_br),
            Err(BodyReadError::Decode(_))
        ));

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
}
