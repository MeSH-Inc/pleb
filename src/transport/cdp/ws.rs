use base64::Engine as _;
use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::ServerName;
use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HANDSHAKE_HEADER_BYTES: usize = 32 * 1024;
const MAX_CONTROL_PAYLOAD: usize = 125;
const READ_CHUNK_SIZE: usize = 16 * 1024;
const MAX_RETAINED_BUF_CAP: usize = 256 * 1024;

const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

#[derive(Debug, thiserror::Error)]
pub enum WsError {
    #[error("WebSocket HTTP upgrade failed with status {0}")]
    HttpStatus(u16),
    #[error("{0}")]
    Capacity(&'static str),
    #[error("{0}")]
    Protocol(String),
    #[error("TLS handshake or transport error: {0}")]
    Tls(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("{0}")]
    InvalidRequest(String),
    #[error("WebSocket connection closed")]
    Closed,
}

pub use super::super::http1::MaybeTlsStream;

pub struct WsStream<S> {
    stream: S,
    read_buf: Vec<u8>,
    read_pos: usize,
    write_buf: Vec<u8>,
    write_pos: usize,
    is_client: bool,
    max_frame_size: usize,
    max_message_size: usize,
    frag_opcode: Option<u8>,
    frag_buf: Vec<u8>,
    closed_sent: bool,
    peer_closed: bool,
    rng: SystemRandom,
}

#[derive(Debug, Clone, Copy)]
struct FrameHeader {
    fin: bool,
    opcode: u8,
    mask: Option<[u8; 4]>,
    header_len: usize,
    payload_len: usize,
}

pub fn validate_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7E).contains(&b))
}

fn validate_header_name(name: &str) -> bool {
    super::super::http1::header::is_valid_header_name(name.as_bytes())
}

fn compute_accept_key(ws_key: &str) -> String {
    let mut ctx = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(ws_key.as_bytes());
    ctx.update(WS_GUID.as_bytes());
    let digest = ctx.finish();
    base64::engine::general_purpose::STANDARD.encode(digest.as_ref())
}

async fn read_http_headers<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<(Vec<u8>, usize), WsError> {
    let mut buf = Vec::with_capacity(1024);
    let mut scanned = 0usize;
    loop {
        if let Some(pos) =
            super::super::http1::find_delim_incremental(&buf, b"\r\n\r\n", &mut scanned)
        {
            return Ok((buf, pos + 4));
        }
        if buf.len() >= MAX_HANDSHAKE_HEADER_BYTES {
            return Err(WsError::Protocol(
                "WebSocket handshake headers exceeded 32 KiB limit".into(),
            ));
        }
        let remaining = MAX_HANDSHAKE_HEADER_BYTES - buf.len();
        let to_read = remaining.min(4096);
        buf.reserve(to_read);
        let mut read_buf = ReadBuf::uninit(&mut buf.spare_capacity_mut()[..to_read]);
        let n = std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_read(cx, &mut read_buf))
            .await
            .map(|()| read_buf.filled().len())?;
        if n == 0 {
            return Err(WsError::Protocol(
                "unexpected EOF during WebSocket HTTP handshake".into(),
            ));
        }
        // SAFETY: `read_buf.filled()` initialized exactly `n` bytes in `buf`'s spare capacity.
        unsafe {
            buf.set_len(buf.len() + n);
        }
    }
}

pub async fn connect_client(
    url: &Url,
    tcp: TcpStream,
    extra_headers: &[(&str, &str)],
    tls_config: Option<Arc<rustls::ClientConfig>>,
    max_frame_size: usize,
    max_message_size: usize,
) -> Result<WsStream<MaybeTlsStream>, WsError> {
    let scheme = url.scheme();
    if scheme != "ws" && scheme != "wss" {
        return Err(WsError::InvalidRequest(
            "WebSocket URL scheme must be ws or wss".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| WsError::InvalidRequest("WebSocket URL missing host".into()))?;
    let host_header = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let path = if url.path().is_empty() {
        "/"
    } else {
        url.path()
    };
    let target = match url.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    if target
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7F || b == b'\r' || b == b'\n')
    {
        return Err(WsError::InvalidRequest(
            "invalid WebSocket request target".into(),
        ));
    }
    for (name, value) in extra_headers {
        if !validate_header_name(name) || !validate_header_value(value) {
            return Err(WsError::InvalidRequest(
                "invalid WebSocket handshake header".into(),
            ));
        }
    }

    let mut stream = if scheme == "wss" {
        let cfg = tls_config
            .ok_or_else(|| WsError::Tls("missing rustls ClientConfig for wss://".into()))?;
        let sni_host = host.trim_start_matches('[').trim_end_matches(']');
        let server_name = ServerName::try_from(sni_host.to_string())
            .map_err(|_| WsError::InvalidRequest("invalid TLS server name".into()))?;
        let connector = TlsConnector::from(cfg);
        let tls_stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| WsError::Tls(e.to_string()))?;
        MaybeTlsStream::Tls(Box::new(tls_stream))
    } else {
        MaybeTlsStream::Plain(tcp)
    };

    let rng = SystemRandom::new();
    let mut nonce = [0u8; 16];
    rng.fill(&mut nonce)
        .map_err(|_| WsError::Protocol("failed to generate WebSocket handshake nonce".into()))?;
    let ws_key = base64::engine::general_purpose::STANDARD.encode(nonce);
    let expected_accept = compute_accept_key(&ws_key);

    let mut req = format!(
        "GET {target} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: {ws_key}\r\n"
    );
    for (name, value) in extra_headers {
        req.push_str(name);
        req.push_str(": ");
        req.push_str(value);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let (read_buf, header_end) = read_http_headers(&mut stream).await?;
    let header_block = std::str::from_utf8(&read_buf[..header_end - 4])
        .map_err(|_| WsError::Protocol("non-UTF-8 WebSocket handshake response".into()))?;
    let mut lines = header_block.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| WsError::Protocol("empty WebSocket handshake response".into()))?;
    let (version, rest) = status_line
        .split_once(' ')
        .ok_or_else(|| WsError::Protocol("malformed WebSocket HTTP status line".into()))?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(WsError::Protocol(
            "unsupported HTTP version in WebSocket handshake".into(),
        ));
    }
    let code_str = rest
        .split_whitespace()
        .next()
        .ok_or_else(|| WsError::Protocol("missing HTTP status code".into()))?;
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WsError::Protocol("malformed HTTP status code".into()));
    }
    let status_code: u16 = code_str
        .parse()
        .map_err(|_| WsError::Protocol("invalid HTTP status code".into()))?;
    if status_code != 101 {
        // Drop read_buf immediately without retaining any response headers or body.
        return Err(WsError::HttpStatus(status_code));
    }

    let mut has_upgrade_ws = false;
    let mut has_connection_upgrade = false;
    let mut accept_header: Option<&str> = None;

    for line in lines {
        let Some((raw_name, raw_val)) = line.split_once(':') else {
            return Err(WsError::Protocol(
                "malformed HTTP header in WebSocket 101 response".into(),
            ));
        };
        let name = raw_name.trim();
        let val = raw_val.trim_matches(|c| c == ' ' || c == '\t');
        if name.eq_ignore_ascii_case("upgrade") {
            if val
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("websocket"))
            {
                has_upgrade_ws = true;
            }
        } else if name.eq_ignore_ascii_case("connection") {
            if val
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
            {
                has_connection_upgrade = true;
            }
        } else if name.eq_ignore_ascii_case("sec-websocket-accept") {
            if accept_header.is_some() {
                return Err(WsError::Protocol(
                    "duplicate Sec-WebSocket-Accept header".into(),
                ));
            }
            accept_header = Some(val);
        }
    }

    if !has_upgrade_ws || !has_connection_upgrade {
        return Err(WsError::Protocol(
            "missing Upgrade/Connection websocket headers in 101 response".into(),
        ));
    }
    if accept_header != Some(expected_accept.as_str()) {
        return Err(WsError::Protocol(
            "invalid Sec-WebSocket-Accept header in 101 response".into(),
        ));
    }

    Ok(WsStream::new(
        stream,
        read_buf,
        header_end,
        true,
        max_frame_size,
        max_message_size,
    ))
}

pub async fn accept_server<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
) -> Result<WsStream<S>, WsError> {
    accept_server_with_headers(stream, |_, _| Ok(())).await
}

pub async fn accept_server_with_headers<S, F>(
    mut stream: S,
    on_headers: F,
) -> Result<WsStream<S>, WsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&str, &HashMap<String, String>) -> Result<(), u16>,
{
    let (read_buf, header_end) = read_http_headers(&mut stream).await?;
    let header_block = std::str::from_utf8(&read_buf[..header_end - 4])
        .map_err(|_| WsError::Protocol("non-UTF-8 WebSocket client request".into()))?;
    let mut lines = header_block.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| WsError::Protocol("empty WebSocket client request".into()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| WsError::Protocol("missing HTTP method".into()))?;
    let uri = parts
        .next()
        .ok_or_else(|| WsError::Protocol("missing HTTP request target".into()))?;
    if method != "GET" {
        return Err(WsError::Protocol(
            "WebSocket upgrade request must use GET".into(),
        ));
    }

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(
                k.trim().to_ascii_lowercase(),
                v.trim_matches(|c| c == ' ' || c == '\t').to_string(),
            );
        }
    }

    if let Err(status) = on_headers(uri, &headers) {
        let resp =
            format!("HTTP/1.1 {status} Rejected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        return Err(WsError::HttpStatus(status));
    }

    let ws_key = headers
        .get("sec-websocket-key")
        .ok_or_else(|| WsError::Protocol("missing Sec-WebSocket-Key header".into()))?;
    let accept = compute_accept_key(ws_key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\
         \r\n"
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;

    Ok(WsStream::new(
        stream,
        read_buf,
        header_end,
        false,
        super::MAX_HTML_BYTES,
        super::MAX_HTML_BYTES,
    ))
}

impl<S> WsStream<S> {
    fn new(
        stream: S,
        mut read_buf: Vec<u8>,
        mut read_pos: usize,
        is_client: bool,
        max_frame_size: usize,
        max_message_size: usize,
    ) -> Self {
        if read_pos >= read_buf.len() {
            read_buf.clear();
            read_pos = 0;
        }
        Self {
            stream,
            read_buf,
            read_pos,
            write_buf: Vec::new(),
            write_pos: 0,
            is_client,
            max_frame_size,
            max_message_size,
            frag_opcode: None,
            frag_buf: Vec::new(),
            closed_sent: false,
            peer_closed: false,
            rng: SystemRandom::new(),
        }
    }

    fn buffered(&self) -> &[u8] {
        &self.read_buf[self.read_pos..]
    }

    fn consume(&mut self, n: usize) {
        self.read_pos += n;
        if self.read_pos >= self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
            if self.read_buf.capacity() > MAX_RETAINED_BUF_CAP {
                self.read_buf.shrink_to(READ_CHUNK_SIZE);
            }
        } else if self.read_pos >= 8192 {
            self.read_buf.drain(..self.read_pos);
            self.read_pos = 0;
        }
    }

    fn try_parse_frame_header(&self) -> Result<Option<FrameHeader>, WsError> {
        let buf = self.buffered();
        if buf.len() < 2 {
            return Ok(None);
        }
        let b0 = buf[0];
        let b1 = buf[1];
        let fin = (b0 & 0x80) != 0;
        let rsv = b0 & 0x70;
        let opcode = b0 & 0x0F;
        if rsv != 0 {
            return Err(WsError::Protocol(
                "non-zero RSV bits in WebSocket frame".into(),
            ));
        }
        if !matches!(
            opcode,
            OP_CONTINUATION | OP_TEXT | OP_BINARY | OP_CLOSE | OP_PING | OP_PONG
        ) {
            return Err(WsError::Protocol(format!(
                "unsupported WebSocket opcode 0x{opcode:x}"
            )));
        }

        let masked = (b1 & 0x80) != 0;
        if self.is_client && masked {
            return Err(WsError::Protocol(
                "server sent masked WebSocket frame".into(),
            ));
        }
        if !self.is_client && !masked {
            return Err(WsError::Protocol(
                "client sent unmasked WebSocket frame".into(),
            ));
        }

        let len7 = b1 & 0x7F;
        let mut cursor = 2usize;
        let payload_len_u64: u64 = match len7 {
            0..=125 => u64::from(len7),
            126 => {
                if buf.len() < cursor + 2 {
                    return Ok(None);
                }
                let val = u16::from_be_bytes([buf[cursor], buf[cursor + 1]]);
                if val < 126 {
                    return Err(WsError::Protocol(
                        "non-minimal 16-bit WebSocket payload length encoding".into(),
                    ));
                }
                cursor += 2;
                u64::from(val)
            }
            127 => {
                if buf.len() < cursor + 8 {
                    return Ok(None);
                }
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&buf[cursor..cursor + 8]);
                cursor += 8;
                let val = u64::from_be_bytes(bytes);
                if (val & (1u64 << 63)) != 0 {
                    return Err(WsError::Protocol(
                        "64-bit WebSocket payload length has MSB set".into(),
                    ));
                }
                if val <= u64::from(u16::MAX) {
                    return Err(WsError::Protocol(
                        "non-minimal 64-bit WebSocket payload length encoding".into(),
                    ));
                }
                val
            }
            _ => unreachable!(),
        };

        let is_control = opcode >= 0x8;
        if is_control {
            if !fin {
                return Err(WsError::Protocol(
                    "fragmented WebSocket control frame".into(),
                ));
            }
            if payload_len_u64 > MAX_CONTROL_PAYLOAD as u64 {
                return Err(WsError::Protocol(
                    "WebSocket control frame payload exceeded 125 bytes".into(),
                ));
            }
        } else {
            match opcode {
                OP_TEXT | OP_BINARY if self.frag_opcode.is_some() => {
                    return Err(WsError::Protocol(
                        "unexpected data frame during fragmented WebSocket message".into(),
                    ));
                }
                OP_CONTINUATION if self.frag_opcode.is_none() => {
                    return Err(WsError::Protocol(
                        "unexpected WebSocket continuation frame".into(),
                    ));
                }
                _ => {}
            }
        }

        // Enforce capacity limits strictly before reading or allocating the payload.
        if payload_len_u64 > self.max_frame_size as u64 {
            return Err(WsError::Capacity("WebSocket frame exceeded maximum size"));
        }
        let payload_len = usize::try_from(payload_len_u64)
            .map_err(|_| WsError::Capacity("WebSocket frame exceeded addressable size"))?;
        if !is_control {
            let total_message = self.frag_buf.len().saturating_add(payload_len);
            if total_message > self.max_message_size {
                return Err(WsError::Capacity("WebSocket message exceeded maximum size"));
            }
        }

        let mask = if masked {
            if buf.len() < cursor + 4 {
                return Ok(None);
            }
            let key = [
                buf[cursor],
                buf[cursor + 1],
                buf[cursor + 2],
                buf[cursor + 3],
            ];
            cursor += 4;
            Some(key)
        } else {
            None
        };

        Ok(Some(FrameHeader {
            fin,
            opcode,
            mask,
            header_len: cursor,
            payload_len,
        }))
    }

    fn queue_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), WsError> {
        if opcode >= 0x8 && payload.len() > MAX_CONTROL_PAYLOAD {
            return Err(WsError::Protocol(
                "outbound WebSocket control frame payload exceeded 125 bytes".into(),
            ));
        }
        let mask_bit = if self.is_client { 0x80u8 } else { 0x00u8 };
        self.write_buf.push(0x80 | (opcode & 0x0F));
        let len = payload.len();
        if len < 126 {
            self.write_buf.push(mask_bit | (len as u8));
        } else if len <= u16::MAX as usize {
            self.write_buf.push(mask_bit | 126);
            self.write_buf
                .extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            self.write_buf.push(mask_bit | 127);
            self.write_buf
                .extend_from_slice(&(len as u64).to_be_bytes());
        }
        if self.is_client {
            let mut mask = [0u8; 4];
            self.rng
                .fill(&mut mask)
                .map_err(|_| WsError::Protocol("failed to generate WebSocket mask key".into()))?;
            self.write_buf.extend_from_slice(&mask);
            let start = self.write_buf.len();
            self.write_buf.extend_from_slice(payload);
            apply_mask(&mut self.write_buf[start..], mask);
        } else {
            self.write_buf.extend_from_slice(payload);
        }
        Ok(())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsStream<S> {
    async fn flush_write_buf(&mut self) -> Result<(), WsError> {
        while self.write_pos < self.write_buf.len() {
            let n = self.stream.write(&self.write_buf[self.write_pos..]).await?;
            if n == 0 {
                return Err(WsError::Closed);
            }
            self.write_pos += n;
        }
        if !self.write_buf.is_empty() {
            self.write_buf.clear();
            self.write_pos = 0;
            if self.write_buf.capacity() > MAX_RETAINED_BUF_CAP {
                self.write_buf.shrink_to(READ_CHUNK_SIZE);
            }
            self.stream.flush().await?;
        }
        Ok(())
    }

    async fn read_more(&mut self) -> Result<usize, WsError> {
        if self.read_pos > 0 && self.read_pos >= self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
        }
        self.read_buf.reserve(READ_CHUNK_SIZE);
        let to_read = self
            .read_buf
            .spare_capacity_mut()
            .len()
            .min(READ_CHUNK_SIZE);
        let mut read_buf = ReadBuf::uninit(&mut self.read_buf.spare_capacity_mut()[..to_read]);
        let n = std::future::poll_fn(|cx| Pin::new(&mut self.stream).poll_read(cx, &mut read_buf))
            .await
            .map(|()| read_buf.filled().len())?;
        if n > 0 {
            // SAFETY:
            // - `self.read_buf.reserve(READ_CHUNK_SIZE)` guarantees spare capacity >= `to_read`.
            // - `read_buf` wraps `&mut spare_capacity_mut()[..to_read]`, so `n <= to_read`.
            // - `poll_read` returned `Ok(())`, guaranteeing `n` initialized bytes after `len()`.
            unsafe {
                self.read_buf.set_len(self.read_buf.len() + n);
            }
        }
        Ok(n)
    }

    pub async fn send(&mut self, msg: WsMessage) -> Result<(), WsError> {
        self.flush_write_buf().await?;
        match msg {
            WsMessage::Text(text) => self.queue_frame(OP_TEXT, text.as_bytes())?,
            WsMessage::Binary(bin) => self.queue_frame(OP_BINARY, &bin)?,
            WsMessage::Ping(payload) => self.queue_frame(OP_PING, &payload)?,
            WsMessage::Pong(payload) => self.queue_frame(OP_PONG, &payload)?,
            WsMessage::Close => {
                self.closed_sent = true;
                self.queue_frame(OP_CLOSE, &[])?;
            }
        }
        self.flush_write_buf().await
    }

    pub async fn send_text(&mut self, text: impl AsRef<str>) -> Result<(), WsError> {
        self.flush_write_buf().await?;
        self.queue_frame(OP_TEXT, text.as_ref().as_bytes())?;
        self.flush_write_buf().await
    }

    pub async fn close(&mut self) -> Result<(), WsError> {
        if !self.closed_sent {
            self.send(WsMessage::Close).await?;
        } else {
            self.flush_write_buf().await?;
        }
        if !self.peer_closed {
            // Drain until peer Close frame or EOF (bounded by caller timeout).
            while let Some(msg) = self.recv().await? {
                if matches!(msg, WsMessage::Close) {
                    break;
                }
            }
        }
        Ok(())
    }

    pub async fn recv(&mut self) -> Result<Option<WsMessage>, WsError> {
        self.flush_write_buf().await?;
        loop {
            let Some(hdr) = self.try_parse_frame_header()? else {
                let n = self.read_more().await?;
                if n == 0 {
                    if self.buffered().is_empty() && self.frag_opcode.is_none() {
                        return Ok(None);
                    }
                    return Err(WsError::Closed);
                }
                continue;
            };

            let total_len = hdr
                .header_len
                .checked_add(hdr.payload_len)
                .ok_or(WsError::Capacity("WebSocket frame length overflow"))?;
            if self.buffered().len() < total_len {
                let n = self.read_more().await?;
                if n == 0 {
                    return Err(WsError::Closed);
                }
                continue;
            }

            let payload_start = self.read_pos + hdr.header_len;
            let payload_end = self.read_pos + total_len;
            if hdr.opcode == OP_CONTINUATION {
                let frag_start = self.frag_buf.len();
                self.frag_buf
                    .extend_from_slice(&self.read_buf[payload_start..payload_end]);
                if let Some(mask) = hdr.mask {
                    apply_mask(&mut self.frag_buf[frag_start..], mask);
                }
                self.consume(total_len);
                if hdr.fin {
                    let orig = self.frag_opcode.take().unwrap_or(OP_BINARY);
                    let full = std::mem::take(&mut self.frag_buf);
                    if orig == OP_TEXT {
                        let text = String::from_utf8(full).map_err(|_| {
                            WsError::Protocol(
                                "invalid UTF-8 in fragmented WebSocket text message".into(),
                            )
                        })?;
                        return Ok(Some(WsMessage::Text(text)));
                    }
                    return Ok(Some(WsMessage::Binary(full)));
                }
                continue;
            }

            let mut payload = self.read_buf[payload_start..payload_end].to_vec();
            if let Some(mask) = hdr.mask {
                apply_mask(&mut payload, mask);
            }
            self.consume(total_len);

            match hdr.opcode {
                OP_PING => {
                    if self.is_client && !self.closed_sent {
                        self.queue_frame(OP_PONG, &payload)?;
                        self.flush_write_buf().await?;
                    }
                    return Ok(Some(WsMessage::Ping(payload)));
                }
                OP_PONG => return Ok(Some(WsMessage::Pong(payload))),
                OP_CLOSE => {
                    if payload.len() == 1 {
                        return Err(WsError::Protocol(
                            "WebSocket close frame has 1-byte payload".into(),
                        ));
                    }
                    if payload.len() >= 2 && std::str::from_utf8(&payload[2..]).is_err() {
                        return Err(WsError::Protocol(
                            "WebSocket close frame reason is not valid UTF-8".into(),
                        ));
                    }
                    self.peer_closed = true;
                    return Ok(Some(WsMessage::Close));
                }
                OP_TEXT => {
                    if hdr.fin {
                        let text = String::from_utf8(payload).map_err(|_| {
                            WsError::Protocol("invalid UTF-8 in WebSocket text frame".into())
                        })?;
                        return Ok(Some(WsMessage::Text(text)));
                    }
                    self.frag_opcode = Some(OP_TEXT);
                    self.frag_buf = payload;
                }
                OP_BINARY => {
                    if hdr.fin {
                        return Ok(Some(WsMessage::Binary(payload)));
                    }
                    self.frag_opcode = Some(OP_BINARY);
                    self.frag_buf = payload;
                }
                OP_CONTINUATION => unreachable!(),
                _ => unreachable!(),
            }
        }
    }
}

fn apply_mask(data: &mut [u8], mask: [u8; 4]) {
    for (idx, byte) in data.iter_mut().enumerate() {
        *byte ^= mask[idx & 3];
    }
}

/// Fuzz/regression entry point exercising WebSocket frame header decoding, RFC 6455 §5.2
/// minimal-length and §5.5 control-frame conformance invariants, and payload masking.
#[doc(hidden)]
pub fn fuzz_decode_ws_frame(data: &[u8], is_client: bool) {
    const FUZZ_MAX_FRAME_SIZE: usize = 64 * 1024;
    let ws = WsStream::new(
        tokio::io::empty(),
        data.to_vec(),
        0,
        is_client,
        FUZZ_MAX_FRAME_SIZE,
        FUZZ_MAX_FRAME_SIZE,
    );
    match ws.try_parse_frame_header() {
        Ok(Some(hdr)) => {
            assert!(data.len() >= 2);
            let b0 = data[0];
            let b1 = data[1];
            let len7 = b1 & 0x7F;
            let masked = (b1 & 0x80) != 0;

            assert_eq!(b0 & 0x70, 0, "accepted frame must have zero RSV bits");
            assert!(
                matches!(
                    hdr.opcode,
                    OP_CONTINUATION | OP_TEXT | OP_BINARY | OP_CLOSE | OP_PING | OP_PONG
                ),
                "accepted unsupported opcode 0x{:x}",
                hdr.opcode
            );
            assert_eq!(
                masked, !is_client,
                "masking direction violated RFC 6455 §5.1"
            );
            assert_eq!(hdr.mask.is_some(), masked);
            assert!(hdr.payload_len <= FUZZ_MAX_FRAME_SIZE);
            assert!(hdr.header_len <= data.len());

            // RFC 6455 §5.2: minimal-length encoding enforcement.
            match len7 {
                0..=125 => assert_eq!(hdr.payload_len, usize::from(len7)),
                126 => assert!(
                    (126..=usize::from(u16::MAX)).contains(&hdr.payload_len),
                    "accepted non-minimal 16-bit length {}",
                    hdr.payload_len
                ),
                127 => assert!(
                    hdr.payload_len > usize::from(u16::MAX),
                    "accepted non-minimal 64-bit length {}",
                    hdr.payload_len
                ),
                _ => unreachable!(),
            }

            // RFC 6455 §5.5: control frames must never be fragmented or exceed 125 bytes.
            if hdr.opcode >= 0x8 {
                assert!(hdr.fin, "accepted fragmented WebSocket control frame");
                assert!(
                    hdr.payload_len <= MAX_CONTROL_PAYLOAD,
                    "accepted control frame payload > 125 bytes: {}",
                    hdr.payload_len
                );
                assert!(
                    len7 <= 125,
                    "accepted extended-length WebSocket control frame"
                );
            }

            if let Some(mask) = hdr.mask {
                let mut sample = data
                    .get(hdr.header_len..hdr.header_len.saturating_add(256).min(data.len()))
                    .unwrap_or(&[])
                    .to_vec();
                apply_mask(&mut sample, mask);
            }
        }
        Ok(None) | Err(_) => {
            // Explicitly assert non-minimal 16-bit/64-bit lengths never return Ok(Some(_))
            // (already covered above) and that complete non-minimal headers fail with Protocol.
            if data.len() >= 4 {
                let b0 = data[0];
                let b1 = data[1];
                let rsv = b0 & 0x70;
                let opcode = b0 & 0x0F;
                let masked = (b1 & 0x80) != 0;
                let len7 = b1 & 0x7F;
                let valid_prefix = rsv == 0
                    && matches!(
                        opcode,
                        OP_CONTINUATION | OP_TEXT | OP_BINARY | OP_CLOSE | OP_PING | OP_PONG
                    )
                    && masked == !is_client;
                if valid_prefix && len7 == 126 {
                    let ext = u16::from_be_bytes([data[2], data[3]]);
                    if ext < 126 {
                        assert!(
                            matches!(ws.try_parse_frame_header(), Err(WsError::Protocol(_))),
                            "non-minimal 16-bit length {ext} must be rejected as Protocol error"
                        );
                    }
                } else if valid_prefix && len7 == 127 && data.len() >= 10 {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(&data[2..10]);
                    let ext = u64::from_be_bytes(raw);
                    if (ext & (1u64 << 63)) != 0 || ext <= u64::from(u16::MAX) {
                        assert!(
                            matches!(ws.try_parse_frame_header(), Err(WsError::Protocol(_))),
                            "invalid or non-minimal 64-bit length {ext} must be rejected as Protocol error"
                        );
                    }
                }
            }
        }
    }
}

/// Fuzz/regression entry point asserting WebSocket frame encode -> decode round-trip equality
/// and control-frame length bounds for both client (masked) and server (unmasked) frames.
#[doc(hidden)]
pub fn fuzz_roundtrip_ws_frame(opcode_selector: u8, payload: &[u8], is_client: bool) {
    const MAX_ROUNDTRIP_PAYLOAD: usize = 70 * 1024;
    let payload = &payload[..payload.len().min(MAX_ROUNDTRIP_PAYLOAD)];
    let opcode = match opcode_selector % 5 {
        0 => OP_TEXT,
        1 => OP_BINARY,
        2 => OP_PING,
        3 => OP_PONG,
        _ => OP_CLOSE,
    };

    let mut encoder = WsStream::new(
        tokio::io::empty(),
        Vec::new(),
        0,
        is_client,
        MAX_ROUNDTRIP_PAYLOAD + 1024,
        MAX_ROUNDTRIP_PAYLOAD + 1024,
    );
    let queued = encoder.queue_frame(opcode, payload);
    if opcode >= 0x8 && payload.len() > MAX_CONTROL_PAYLOAD {
        assert!(
            matches!(queued, Err(WsError::Protocol(_))),
            "control frame > 125 bytes must be rejected on encode"
        );
        return;
    }
    queued.expect("valid frame must encode");

    let wire = encoder.write_buf;
    let decoder = WsStream::new(
        tokio::io::empty(),
        wire.clone(),
        0,
        !is_client,
        MAX_ROUNDTRIP_PAYLOAD + 1024,
        MAX_ROUNDTRIP_PAYLOAD + 1024,
    );
    let hdr = decoder
        .try_parse_frame_header()
        .expect("encoded frame header must decode cleanly")
        .expect("complete encoded frame must produce header");

    assert!(hdr.fin);
    assert_eq!(hdr.opcode, opcode);
    assert_eq!(hdr.payload_len, payload.len());
    assert_eq!(hdr.mask.is_some(), is_client);
    assert_eq!(hdr.header_len + hdr.payload_len, wire.len());

    let mut decoded = wire[hdr.header_len..].to_vec();
    if let Some(mask) = hdr.mask {
        apply_mask(&mut decoded, mask);
    }
    assert_eq!(
        decoded.as_slice(),
        payload,
        "WebSocket encode -> decode payload mismatch"
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    async fn loopback_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(addr), listener.accept());
        (client.unwrap(), server.unwrap().0)
    }

    #[test]
    fn rfc6455_accept_key_matches_spec_vector() {
        // RFC 6455 Section 1.3 example key/accept pair.
        assert_eq!(
            compute_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[tokio::test]
    async fn client_server_roundtrip_text_binary_ping_pong_and_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = Url::parse(&format!(
            "ws://127.0.0.1:{}/devtools/page/1?a=b",
            addr.port()
        ))
        .unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_server_with_headers(tcp, |uri, headers| {
                assert_eq!(uri, "/devtools/page/1?a=b");
                assert_eq!(
                    headers.get("cf-access-client-id").map(String::as_str),
                    Some("cid-1")
                );
                Ok(())
            })
            .await
            .unwrap();

            assert_eq!(
                ws.recv().await.unwrap(),
                Some(WsMessage::Text("hello world".into()))
            );
            let large = "x".repeat(70_000);
            ws.send(WsMessage::Text(large.clone())).await.unwrap();
            ws.send(WsMessage::Binary(vec![1, 2, 3, 4])).await.unwrap();
            ws.send(WsMessage::Ping(b"hb".to_vec())).await.unwrap();
            assert_eq!(
                ws.recv().await.unwrap(),
                Some(WsMessage::Pong(b"hb".to_vec()))
            );
            assert_eq!(ws.recv().await.unwrap(), Some(WsMessage::Close));
            ws.send(WsMessage::Close).await.unwrap();
        });

        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut client = connect_client(
            &url,
            tcp,
            &[("CF-Access-Client-Id", "cid-1")],
            None,
            1024 * 1024,
            1024 * 1024,
        )
        .await
        .unwrap();

        client.send_text("hello world").await.unwrap();
        assert_eq!(
            client.recv().await.unwrap(),
            Some(WsMessage::Text("x".repeat(70_000)))
        );
        assert_eq!(
            client.recv().await.unwrap(),
            Some(WsMessage::Binary(vec![1, 2, 3, 4]))
        );
        assert_eq!(
            client.recv().await.unwrap(),
            Some(WsMessage::Ping(b"hb".to_vec()))
        );
        client.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn handles_pipelined_101_fragmented_frames_and_interleaved_ping() {
        let (client_tcp, mut server_tcp) = loopback_pair().await;
        let url = Url::parse("ws://127.0.0.1:9222/ws").unwrap();

        let server = tokio::spawn(async move {
            let (req_buf, header_end) = read_http_headers(&mut server_tcp).await.unwrap();
            let req_str = std::str::from_utf8(&req_buf[..header_end - 4]).unwrap();
            let key = req_str
                .split("\r\n")
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim())
                })
                .unwrap();
            let accept = compute_accept_key(key);

            // Pipeline 101 response + fragmented text ("hel" + interleaved ping + "lo") in one write.
            let mut out = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            .into_bytes();
            // Fragment 1: FIN=0, OP=TEXT, len=3, "hel"
            out.extend_from_slice(&[0x01, 0x03, b'h', b'e', b'l']);
            // Interleaved Ping: FIN=1, OP=PING, len=2, "ok"
            out.extend_from_slice(&[0x89, 0x02, b'o', b'k']);
            // Fragment 2: FIN=1, OP=CONTINUATION, len=2, "lo"
            out.extend_from_slice(&[0x80, 0x02, b'l', b'o']);
            server_tcp.write_all(&out).await.unwrap();
            server_tcp.flush().await.unwrap();

            // Read client's auto-Pong reply.
            let mut pong = [0u8; 8];
            server_tcp.read_exact(&mut pong).await.unwrap();
            assert_eq!(pong[0], 0x8A);
            assert_eq!(pong[1], 0x82);
        });

        let mut client = connect_client(&url, client_tcp, &[], None, 1024, 1024)
            .await
            .unwrap();
        assert_eq!(
            client.recv().await.unwrap(),
            Some(WsMessage::Ping(b"ok".to_vec()))
        );
        assert_eq!(
            client.recv().await.unwrap(),
            Some(WsMessage::Text("hello".into()))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn server_unmasks_fragmented_continuation_in_place() {
        let (mut client_tcp, server_tcp) = loopback_pair().await;
        let client_task = tokio::spawn(async move {
            let req = "GET / HTTP/1.1\r\n\
                       Host: 127.0.0.1\r\n\
                       Upgrade: websocket\r\n\
                       Connection: Upgrade\r\n\
                       Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                       Sec-WebSocket-Version: 13\r\n\r\n";
            client_tcp.write_all(req.as_bytes()).await.unwrap();
            let (_buf, _end) = read_http_headers(&mut client_tcp).await.unwrap();

            let mut out = Vec::new();
            // Fragment 1: FIN=0, OP=TEXT, MASK=1, len=3, "foo"
            let m1 = [0x11, 0x22, 0x33, 0x44];
            let mut p1 = *b"foo";
            apply_mask(&mut p1, m1);
            out.extend_from_slice(&[0x01, 0x83]);
            out.extend_from_slice(&m1);
            out.extend_from_slice(&p1);
            // Fragment 2: FIN=1, OP=CONTINUATION, MASK=1, len=4, " bar" with a different mask key
            let m2 = [0xA5, 0x5A, 0x0F, 0xF0];
            let mut p2 = *b" bar";
            apply_mask(&mut p2, m2);
            out.extend_from_slice(&[0x80, 0x84]);
            out.extend_from_slice(&m2);
            out.extend_from_slice(&p2);
            client_tcp.write_all(&out).await.unwrap();
            client_tcp.flush().await.unwrap();
        });

        let mut server = accept_server(server_tcp).await.unwrap();
        assert_eq!(
            server.recv().await.unwrap(),
            Some(WsMessage::Text("foo bar".into()))
        );
        client_task.await.unwrap();
    }

    #[tokio::test]
    async fn enforces_capacity_limit_without_reading_oversized_payload() {
        let (client_tcp, mut server_tcp) = loopback_pair().await;
        let url = Url::parse("ws://127.0.0.1:9222/ws").unwrap();

        let server = tokio::spawn(async move {
            let (req_buf, header_end) = read_http_headers(&mut server_tcp).await.unwrap();
            let req_str = std::str::from_utf8(&req_buf[..header_end - 4]).unwrap();
            let key = req_str
                .split("\r\n")
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim())
                })
                .unwrap();
            let accept = compute_accept_key(key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            server_tcp.write_all(resp.as_bytes()).await.unwrap();
            // Send only the 10-byte frame header claiming a 100 MiB payload — no body bytes needed!
            let mut frame_hdr = [0u8; 10];
            frame_hdr[0] = 0x81;
            frame_hdr[1] = 127;
            frame_hdr[2..10].copy_from_slice(&(100u64 * 1024 * 1024).to_be_bytes());
            server_tcp.write_all(&frame_hdr).await.unwrap();
            server_tcp.flush().await.unwrap();
        });

        let mut client = connect_client(&url, client_tcp, &[], None, 4096, 4096)
            .await
            .unwrap();
        let err = client.recv().await.unwrap_err();
        assert!(matches!(err, WsError::Capacity(_)), "got {err:?}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_non_101_status_and_invalid_accept_key() {
        let (client_tcp, mut server_tcp) = loopback_pair().await;
        let url = Url::parse("ws://127.0.0.1:9222/ws").unwrap();
        let server = tokio::spawn(async move {
            let _ = read_http_headers(&mut server_tcp).await.unwrap();
            server_tcp
                .write_all(b"HTTP/1.1 403 Forbidden\r\nX-Secret: leaked\r\n\r\nsecret body")
                .await
                .unwrap();
        });
        let err = match connect_client(&url, client_tcp, &[], None, 1024, 1024).await {
            Ok(_) => panic!("expected 403 handshake failure"),
            Err(err) => err,
        };
        assert!(matches!(err, WsError::HttpStatus(403)));
        assert!(!err.to_string().contains("leaked"));
        assert!(!err.to_string().contains("secret body"));
        server.await.unwrap();

        let (client_tcp2, mut server_tcp2) = loopback_pair().await;
        let server2 = tokio::spawn(async move {
            let _ = read_http_headers(&mut server_tcp2).await.unwrap();
            server_tcp2
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: wrong==\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let err2 = match connect_client(&url, client_tcp2, &[], None, 1024, 1024).await {
            Ok(_) => panic!("expected invalid accept key failure"),
            Err(err) => err,
        };
        assert!(matches!(err2, WsError::Protocol(_)));
        server2.await.unwrap();
    }

    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len() + 4);
        out.push(tag);
        if body.len() < 128 {
            out.push(body.len() as u8);
        } else if body.len() < 256 {
            out.push(0x81);
            out.push(body.len() as u8);
        } else {
            out.push(0x82);
            out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(body);
        out
    }

    fn generate_test_loopback_cert() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        use ring::signature::{Ed25519KeyPair, KeyPair};

        let rng = SystemRandom::new();
        let ca_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let ca_kp = Ed25519KeyPair::from_pkcs8(ca_pkcs8.as_ref()).unwrap();
        let leaf_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let leaf_kp = Ed25519KeyPair::from_pkcs8(leaf_pkcs8.as_ref()).unwrap();

        // Ed25519 AlgorithmIdentifier: SEQUENCE { OID 1.3.101.112 }
        let alg_id = der_tlv(0x30, &der_tlv(0x06, &[0x2B, 0x65, 0x70]));
        let cn_name = |cn: &[u8]| {
            let attr = der_tlv(
                0x30,
                &[der_tlv(0x06, &[0x55, 0x04, 0x03]), der_tlv(0x0C, cn)].concat(),
            );
            der_tlv(0x30, &der_tlv(0x31, &attr))
        };
        let spki = |kp: &Ed25519KeyPair| {
            let mut bits = vec![0x00];
            bits.extend_from_slice(kp.public_key().as_ref());
            der_tlv(0x30, &[alg_id.clone(), der_tlv(0x03, &bits)].concat())
        };
        let sign_cert = |tbs: Vec<u8>, signer: &Ed25519KeyPair| {
            let sig = signer.sign(&tbs);
            let mut sig_bits = vec![0x00];
            sig_bits.extend_from_slice(sig.as_ref());
            der_tlv(
                0x30,
                &[tbs, alg_id.clone(), der_tlv(0x03, &sig_bits)].concat(),
            )
        };
        let validity = der_tlv(
            0x30,
            &[
                der_tlv(0x17, b"200101000000Z"),
                der_tlv(0x17, b"491231235959Z"),
            ]
            .concat(),
        );
        let ca_name = cn_name(b"pleb-test-ca");
        let leaf_name = cn_name(b"localhost");

        // Self-signed CA certificate (BasicConstraints cA=TRUE)
        let bc_val = der_tlv(0x30, &der_tlv(0x01, &[0xFF]));
        let bc_ext = der_tlv(
            0x30,
            &[
                der_tlv(0x06, &[0x55, 0x1D, 0x13]),
                der_tlv(0x01, &[0xFF]),
                der_tlv(0x04, &bc_val),
            ]
            .concat(),
        );
        let ca_tbs = der_tlv(
            0x30,
            &[
                der_tlv(0xA0, &der_tlv(0x02, &[0x02])),
                der_tlv(0x02, &[0x01]),
                alg_id.clone(),
                ca_name.clone(),
                validity.clone(),
                ca_name.clone(),
                spki(&ca_kp),
                der_tlv(0xA3, &der_tlv(0x30, &bc_ext)),
            ]
            .concat(),
        );
        let ca_cert = sign_cert(ca_tbs, &ca_kp);

        // End-entity leaf certificate signed by CA (SAN DNS:localhost + IP:127.0.0.1)
        let san_val = der_tlv(
            0x30,
            &[der_tlv(0x82, b"localhost"), der_tlv(0x87, &[127, 0, 0, 1])].concat(),
        );
        let san_ext = der_tlv(
            0x30,
            &[der_tlv(0x06, &[0x55, 0x1D, 0x11]), der_tlv(0x04, &san_val)].concat(),
        );
        let leaf_tbs = der_tlv(
            0x30,
            &[
                der_tlv(0xA0, &der_tlv(0x02, &[0x02])),
                der_tlv(0x02, &[0x02]),
                alg_id.clone(),
                ca_name,
                validity,
                leaf_name,
                spki(&leaf_kp),
                der_tlv(0xA3, &der_tlv(0x30, &san_ext)),
            ]
            .concat(),
        );
        let leaf_cert = sign_cert(leaf_tbs, &ca_kp);
        (ca_cert, leaf_cert, leaf_pkcs8.as_ref().to_vec())
    }

    /// A TLS acceptor for `127.0.0.1` and a client config that trusts its certificate.
    pub(crate) fn loopback_tls() -> (tokio_rustls::TlsAcceptor, Arc<rustls::ClientConfig>) {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

        let (ca_cert_der, leaf_cert_der, leaf_key_pkcs8) = generate_test_loopback_cert();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(leaf_cert_der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key_pkcs8)),
            )
            .unwrap();
        let mut trusted_roots = rustls::RootCertStore::empty();
        trusted_roots
            .add(CertificateDer::from(ca_cert_der))
            .expect("valid Ed25519 test CA cert");
        let client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(trusted_roots)
            .with_no_client_auth();
        (Arc::new(server_cfg).into(), Arc::new(client_cfg))
    }

    #[tokio::test]
    async fn wss_tls_handshake_sni_ip_san_roundtrip_and_untrusted_rejection() {
        let (acceptor, trusted_client_cfg) = loopback_tls();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let untrusted_client_cfg = Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Serve 3 sequential connections: DNS SNI, IP SAN, and untrusted client.
            for _ in 0..3 {
                let (tcp, _) = listener.accept().await.unwrap();
                let Ok(tls_stream) = acceptor.accept(tcp).await else {
                    continue;
                };
                let mut ws = accept_server_with_headers(tls_stream, |uri, headers| {
                    assert_eq!(uri, "/devtools/browser");
                    assert_eq!(
                        headers.get("cf-access-client-id").map(String::as_str),
                        Some("tls-cid")
                    );
                    Ok(())
                })
                .await
                .unwrap();

                assert_eq!(
                    ws.recv().await.unwrap(),
                    Some(WsMessage::Text("tls-ping".into()))
                );
                ws.send(WsMessage::Ping(b"tls".to_vec())).await.unwrap();
                assert_eq!(
                    ws.recv().await.unwrap(),
                    Some(WsMessage::Pong(b"tls".to_vec()))
                );
                ws.send(WsMessage::Text("tls-ok".into())).await.unwrap();
                assert_eq!(ws.recv().await.unwrap(), Some(WsMessage::Close));
                ws.send(WsMessage::Close).await.unwrap();
            }
        });

        // 1. DNS SNI (`wss://localhost:<port>/devtools/browser`)
        let dns_url =
            Url::parse(&format!("wss://localhost:{}/devtools/browser", addr.port())).unwrap();
        let tcp1 = TcpStream::connect(addr).await.unwrap();
        let mut ws1 = connect_client(
            &dns_url,
            tcp1,
            &[("CF-Access-Client-Id", "tls-cid")],
            Some(Arc::clone(&trusted_client_cfg)),
            1024 * 1024,
            1024 * 1024,
        )
        .await
        .expect("trusted wss://localhost handshake");
        ws1.send_text("tls-ping").await.unwrap();
        assert_eq!(
            ws1.recv().await.unwrap(),
            Some(WsMessage::Ping(b"tls".to_vec()))
        );
        assert_eq!(
            ws1.recv().await.unwrap(),
            Some(WsMessage::Text("tls-ok".into()))
        );
        ws1.close().await.unwrap();

        // 2. IP SAN (`wss://127.0.0.1:<port>/devtools/browser`)
        let ip_url =
            Url::parse(&format!("wss://127.0.0.1:{}/devtools/browser", addr.port())).unwrap();
        let tcp2 = TcpStream::connect(addr).await.unwrap();
        let mut ws2 = connect_client(
            &ip_url,
            tcp2,
            &[("CF-Access-Client-Id", "tls-cid")],
            Some(trusted_client_cfg),
            1024 * 1024,
            1024 * 1024,
        )
        .await
        .expect("trusted wss://127.0.0.1 handshake");
        ws2.send_text("tls-ping").await.unwrap();
        assert_eq!(
            ws2.recv().await.unwrap(),
            Some(WsMessage::Ping(b"tls".to_vec()))
        );
        assert_eq!(
            ws2.recv().await.unwrap(),
            Some(WsMessage::Text("tls-ok".into()))
        );
        ws2.close().await.unwrap();

        // 3. Untrusted root must fail with WsError::Tls
        let tcp3 = TcpStream::connect(addr).await.unwrap();
        let err = match connect_client(
            &dns_url,
            tcp3,
            &[],
            Some(untrusted_client_cfg),
            1024 * 1024,
            1024 * 1024,
        )
        .await
        {
            Ok(_) => panic!("expected untrusted TLS cert rejection"),
            Err(err) => err,
        };
        assert!(matches!(err, WsError::Tls(_)), "got {err:?}");

        server.await.unwrap();
    }

    #[test]
    fn rfc6455_minimal_length_enforcement_and_roundtrip_boundaries() {
        // Non-minimal 16-bit encoding (< 126) must fail with WsError::Protocol.
        for bad_16 in [0u16, 1, 5, 125] {
            let mut frame = vec![0x81, 126];
            frame.extend_from_slice(&bad_16.to_be_bytes());
            let ws = WsStream::new(tokio::io::empty(), frame, 0, true, 64 * 1024, 64 * 1024);
            assert!(
                matches!(ws.try_parse_frame_header(), Err(WsError::Protocol(_))),
                "16-bit extended length {bad_16} must be rejected"
            );
        }

        // Minimal 16-bit encoding (126) must succeed.
        let mut ok_16 = vec![0x81, 126];
        ok_16.extend_from_slice(&126u16.to_be_bytes());
        let ws_ok_16 = WsStream::new(tokio::io::empty(), ok_16, 0, true, 64 * 1024, 64 * 1024);
        assert_eq!(
            ws_ok_16
                .try_parse_frame_header()
                .unwrap()
                .unwrap()
                .payload_len,
            126
        );

        // Non-minimal 64-bit encoding (<= 65535) must fail with WsError::Protocol.
        for bad_64 in [0u64, 5, 125, 126, 65_535] {
            let mut frame = vec![0x81, 127];
            frame.extend_from_slice(&bad_64.to_be_bytes());
            let ws = WsStream::new(tokio::io::empty(), frame, 0, true, 128 * 1024, 128 * 1024);
            assert!(
                matches!(ws.try_parse_frame_header(), Err(WsError::Protocol(_))),
                "64-bit extended length {bad_64} must be rejected"
            );
        }

        // Minimal 64-bit encoding (65536) must succeed.
        let mut ok_64 = vec![0x81, 127];
        ok_64.extend_from_slice(&65_536u64.to_be_bytes());
        let ws_ok_64 = WsStream::new(tokio::io::empty(), ok_64, 0, true, 128 * 1024, 128 * 1024);
        assert_eq!(
            ws_ok_64
                .try_parse_frame_header()
                .unwrap()
                .unwrap()
                .payload_len,
            65_536
        );

        // Encode -> decode round-trip across 7-bit, 16-bit, and 64-bit length boundaries.
        for len in [0usize, 1, 125, 126, 127, 65_535, 65_536] {
            let payload = vec![0x5Au8; len];
            for is_client in [true, false] {
                fuzz_roundtrip_ws_frame(0, &payload, is_client);
                fuzz_roundtrip_ws_frame(1, &payload, is_client);
                fuzz_roundtrip_ws_frame(2, &payload, is_client);
            }
        }
    }
}
