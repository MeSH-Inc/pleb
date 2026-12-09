use brotli_decompressor::DecompressorWriter;
use flate2::write::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use reqwest::header::{HeaderMap, CONTENT_ENCODING};
use std::io::{self, Write};

const MAX_CONTENT_ENCODING_LAYERS: usize = 4;
const BROTLI_BUFFER_SIZE: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentEncoding {
    Gzip,
    Deflate,
    Brotli,
}

#[derive(Debug)]
pub(crate) enum BodyReadError {
    Transport(reqwest::Error),
    TooLarge { limit_bytes: usize },
    Decode(String),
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
/// Returns `Ok(None)` when no decoding should be applied (no header, `identity` only, or any
/// unrecognized encoding token so unknown encodings pass through unmodified).
pub(crate) fn parse_content_encodings(
    headers: &HeaderMap,
) -> Result<Option<Vec<ContentEncoding>>, BodyReadError> {
    let mut encodings = Vec::new();
    for value in headers.get_all(CONTENT_ENCODING) {
        let Ok(raw) = value.to_str() else {
            return Ok(None);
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
                } else if trimmed.eq_ignore_ascii_case("br") {
                    ContentEncoding::Brotli
                } else {
                    return Ok(None);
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
    Brotli(Box<DecompressorWriter<BoundedVecWriter>>),
}

impl StreamingDecoder {
    fn new(encoding: ContentEncoding, limit: usize) -> Self {
        match encoding {
            ContentEncoding::Gzip => Self::Gzip(MultiGzDecoder::new(BoundedVecWriter::new(limit))),
            ContentEncoding::Deflate => Self::DeflatePending {
                pending: Vec::with_capacity(2),
                limit,
            },
            ContentEncoding::Brotli => Self::Brotli(Box::new(DecompressorWriter::new(
                BoundedVecWriter::new(limit),
                BROTLI_BUFFER_SIZE,
            ))),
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
            Self::Brotli(d) => d.write_all(chunk),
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
            Self::Brotli(d) => d.get_ref().exceeded,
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
            Self::Brotli(mut d) => {
                if let Err(err) = d.flush() {
                    if d.get_ref().exceeded {
                        return Err(BodyReadError::TooLarge { limit_bytes: limit });
                    }
                    return Err(BodyReadError::Decode(format!(
                        "failed to flush brotli response body: {err}"
                    )));
                }
                match d.into_inner() {
                    Ok(w) => Ok(w.buf),
                    Err(w) if w.exceeded => Err(BodyReadError::TooLarge { limit_bytes: limit }),
                    Err(_) => Err(BodyReadError::Decode(
                        "failed to finalize brotli response body: truncated or corrupt stream"
                            .into(),
                    )),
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

/// Reads a `reqwest::Response` body while streaming bounded `Content-Encoding` decompression
/// (`gzip`, `deflate`, `br`, and stacked combinations) directly into a `limit`-capped buffer.
pub(crate) async fn read_reqwest_body_bounded(
    resp: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
    use flate2::Compression;
    use reqwest::header::HeaderValue;

    #[test]
    fn decodes_multi_member_gzip_zlib_raw_deflate_and_brotli() {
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

        // 4. Valid RFC 7932 brotli stream for "hello brotli":
        //    WBITS=16 (0), ISLAST=0 (0), MNIBBLES=4 (00), MLEN-1=11 (0x000b),
        //    ISUNCOMPRESSED=1, zero-pad to byte boundary -> 0xb0, 0x00, 0x10,
        //    followed by 12 raw bytes and empty final meta-block 0x03.
        let brotli_hello: &[u8] = b"\xb0\x00\x10hello brotli\x03";
        assert_eq!(
            decode_single_layer(brotli_hello, ContentEncoding::Brotli, 64).unwrap(),
            b"hello brotli"
        );
        let br_too_large =
            decode_single_layer(brotli_hello, ContentEncoding::Brotli, 5).unwrap_err();
        assert!(matches!(
            br_too_large,
            BodyReadError::TooLarge { limit_bytes: 5 }
        ));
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
        headers.append(CONTENT_ENCODING, HeaderValue::from_static("gzip, br"));
        assert_eq!(
            parse_content_encodings(&headers).unwrap(),
            Some(vec![ContentEncoding::Gzip, ContentEncoding::Brotli])
        );

        let mut unknown = HeaderMap::new();
        unknown.append(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        assert_eq!(parse_content_encodings(&unknown).unwrap(), None);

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
            decode_single_layer(b"\xff\xff\xff\xff", ContentEncoding::Brotli, 64),
            Err(BodyReadError::Decode(_))
        ));
    }
}
