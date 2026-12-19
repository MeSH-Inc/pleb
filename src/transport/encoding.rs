use super::http1::header::{HeaderMap, CONTENT_ENCODING};
use super::http1::{Http1Error, Http1Response};
use flate2::write::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use std::io::{self, Write};

const MAX_CONTENT_ENCODING_LAYERS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentEncoding {
    Gzip,
    Deflate,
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
pub(crate) fn parse_content_encodings(
    headers: &HeaderMap,
) -> Result<Option<Vec<ContentEncoding>>, BodyReadError> {
    let mut encodings = Vec::new();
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
            let enc =
                if trimmed.eq_ignore_ascii_case("gzip") || trimmed.eq_ignore_ascii_case("x-gzip") {
                    ContentEncoding::Gzip
                } else if trimmed.eq_ignore_ascii_case("deflate") {
                    ContentEncoding::Deflate
                } else {
                    return Err(BodyReadError::UnsupportedEncoding(format!(
                    "unsupported Content-Encoding '{trimmed}' (supported: gzip, deflate, identity)"
                )));
                };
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

fn looks_like_zlib_header(b0: u8, b1: u8) -> bool {
    (b0 & 0x0F) == 8 && (b0 >> 4) <= 7 && (((u16::from(b0) << 8) | u16::from(b1)) % 31 == 0)
}

enum StreamingDecoder {
    Gzip(MultiGzDecoder<BoundedVecWriter>),
    DeflatePending { pending: Vec<u8>, limit: usize },
    Zlib(ZlibDecoder<BoundedVecWriter>),
    RawDeflate(DeflateDecoder<BoundedVecWriter>),
}

impl StreamingDecoder {
    fn new(encoding: ContentEncoding, limit: usize) -> Self {
        match encoding {
            ContentEncoding::Gzip => Self::Gzip(MultiGzDecoder::new(BoundedVecWriter::new(limit))),
            ContentEncoding::Deflate => Self::DeflatePending {
                pending: Vec::with_capacity(2),
                limit,
            },
        }
    }

    fn write_chunk(&mut self, chunk: &[u8], limit: usize) -> Result<(), BodyReadError> {
        if chunk.is_empty() {
            return Ok(());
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
            Self::DeflatePending { .. } => unreachable!(),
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
            Self::DeflatePending { .. } => false,
        }
    }

    fn finish(self, limit: usize) -> Result<Vec<u8>, BodyReadError> {
        match self {
            Self::Gzip(mut d) => {
                if let Err(err) = d.try_finish() {
                    if d.get_ref().exceeded {
                        return Err(BodyReadError::TooLarge { limit_bytes: limit });
                    }
                    return Err(BodyReadError::Decode(format!(
                        "failed to finalize gzip response body: {err}"
                    )));
                }
                match d.finish() {
                    Ok(w) => Ok(w.buf),
                    Err(err) => Err(BodyReadError::Decode(format!(
                        "failed to finalize gzip response body: {err}"
                    ))),
                }
            }
            Self::DeflatePending { pending, .. } => {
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
                match d.finish() {
                    Ok(w) => Ok(w.buf),
                    Err(err) => Err(BodyReadError::Decode(format!(
                        "failed to finalize deflate response body: {err}"
                    ))),
                }
            }
            Self::Zlib(mut d) => {
                if let Err(err) = d.try_finish() {
                    if d.get_ref().exceeded {
                        return Err(BodyReadError::TooLarge { limit_bytes: limit });
                    }
                    return Err(BodyReadError::Decode(format!(
                        "failed to finalize zlib deflate response body: {err}"
                    )));
                }
                match d.finish() {
                    Ok(w) => Ok(w.buf),
                    Err(err) => Err(BodyReadError::Decode(format!(
                        "failed to finalize zlib deflate response body: {err}"
                    ))),
                }
            }
            Self::RawDeflate(mut d) => {
                if let Err(err) = d.try_finish() {
                    if d.get_ref().exceeded {
                        return Err(BodyReadError::TooLarge { limit_bytes: limit });
                    }
                    return Err(BodyReadError::Decode(format!(
                        "failed to finalize raw deflate response body: {err}"
                    )));
                }
                match d.finish() {
                    Ok(w) => Ok(w.buf),
                    Err(err) => Err(BodyReadError::Decode(format!(
                        "failed to finalize raw deflate response body: {err}"
                    ))),
                }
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
    decoder.finish(limit)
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
        while let Some(chunk) = resp.chunk().await.map_err(BodyReadError::Transport)? {
            if chunk.len() > limit.saturating_sub(body.len()) {
                return Err(BodyReadError::TooLarge { limit_bytes: limit });
            }
            body.extend_from_slice(&chunk);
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

    while let Some(chunk) = resp.chunk().await.map_err(BodyReadError::Transport)? {
        if chunk.is_empty() {
            continue;
        }
        wire_bytes = wire_bytes.saturating_add(chunk.len());
        if wire_bytes > wire_cap {
            return Err(BodyReadError::TooLarge { limit_bytes: limit });
        }
        decoder.write_chunk(&chunk, limit)?;
    }

    if wire_bytes == 0 {
        // Servers frequently emit `Content-Encoding: gzip` on 0-byte 204/304/error bodies.
        return Ok(Vec::new());
    }

    let mut current = decoder.finish(limit)?;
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
    decoder.finish(limit)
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
#[allow(dead_code)] // Re-exported from `src/transport/mod.rs` once Wave 1 `arch-cache` lands.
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
            }
        }
    }
    for unsupported in ["br", "zstd", "gzip, br", "deflate, zstd"] {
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

    // 2. Fuzz raw untrusted bytes through gzip, deflate (zlib + raw), and stacked decoders.
    fuzz_decode_layers(&[ContentEncoding::Gzip], bounded);
    fuzz_decode_layers(&[ContentEncoding::Deflate], bounded);
    fuzz_decode_layers(&[ContentEncoding::Gzip, ContentEncoding::Deflate], bounded);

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
        assert!(matches!(
            parse_content_encodings(&brotli),
            Err(BodyReadError::UnsupportedEncoding(_))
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
}
