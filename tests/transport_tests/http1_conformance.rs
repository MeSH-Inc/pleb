//! Deterministic HTTP/1.1 conformance suite for `pleb`'s owned HTTP/1.1 client (S09).
//!
//! Covers RFC 9110/9112 framing, 1xx interim responses, chunked extensions & trailers,
//! bodyless 204/304 responses, keep-alive connection pooling + stale-socket recovery,
//! explicit unsupported `Content-Encoding` errors (br/zstd), and SOCKS5h/HTTP proxy routing.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use pleb::transport::{
    transport_error_kind, RequestHeaderOptions, TransportClient, TransportErrorKind,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn read_request_head(sock: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = sock.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16384 {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn http1_handles_1xx_interim_chunk_extensions_trailers_and_bodyless_statuses() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let req = read_request_head(&mut sock).await;
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp: &[u8] = match path {
                    "/interim" => {
                        b"HTTP/1.1 100 Continue\r\n\r\n\
                          HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\n\
                          HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nafter-1xx!"
                    }
                    "/chunked-ext-trailer" => {
                        b"HTTP/1.1 200 OK\r\n\
                          Content-Type: text/plain\r\n\
                          Transfer-Encoding: chunked\r\n\
                          Trailer: X-Checksum\r\n\
                          Connection: close\r\n\r\n\
                          5;ext=alpha;foo=\"bar\"\r\nhello\r\n\
                          6;ext=beta\r\n world\r\n\
                          0;final=1\r\n\
                          X-Checksum: deadbeef\r\n\r\n"
                    }
                    "/no-content" => {
                        b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
                    }
                    "/not-modified-br" => {
                        b"HTTP/1.1 304 Not Modified\r\nContent-Encoding: br\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n"
                    }
                    "/conflicting-cl" => {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello"
                    }
                    _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                };
                let _ = sock.write_all(resp).await;
            });
        }
    });

    let client = TransportClient::new_http1(None, Duration::from_secs(5)).unwrap();
    assert_eq!(client.transport_name(), "http1");

    // 1. 100 Continue + 103 Early Hints skipped transparently before final 200 OK.
    let r = client.get(&format!("http://{addr}/interim")).await.unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), "after-1xx!");

    // 2. Chunked transfer with chunk extensions and trailing headers.
    let r = client
        .get(&format!("http://{addr}/chunked-ext-trailer"))
        .await
        .unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), "hello world");

    // 3. Bodyless 204 No Content and 304 Not Modified (even carrying Content-Encoding: br).
    let r204 = client
        .get(&format!("http://{addr}/no-content"))
        .await
        .unwrap();
    assert_eq!(r204.status, 204);
    assert!(r204.body.is_empty());

    let r304 = client
        .get_with_request_options(
            &format!("http://{addr}/not-modified-br"),
            Duration::from_secs(5),
            65536,
            &RequestHeaderOptions {
                if_none_match: Some("\"v1\"".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(r304.status, 304);
    assert!(r304.body.is_empty());

    // 4. Conflicting duplicate Content-Length headers fail closed.
    let bad = client
        .get(&format!("http://{addr}/conflicting-cl"))
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&bad),
        Some(TransportErrorKind::Network)
    );

    server.abort();
}

#[tokio::test]
async fn http1_reuses_pooled_keepalive_and_recovers_from_stale_idle_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_srv = Arc::clone(&accepts);

    let server = tokio::spawn(async move {
        // First TCP connection serves 2 keep-alive requests, then closes abruptly
        // so the 3rd request hits a stale pooled socket and must recover cleanly on connection #2.
        let (mut sock1, _) = listener.accept().await.unwrap();
        accepts_srv.fetch_add(1, Ordering::SeqCst);
        for seq in 1..=2 {
            let _ = read_request_head(&mut sock1).await;
            let body = format!("conn1-req{seq}");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                body.len()
            );
            sock1.write_all(resp.as_bytes()).await.unwrap();
        }
        drop(sock1);

        // Second TCP connection handles the recovered 3rd request.
        let (mut sock2, _) = listener.accept().await.unwrap();
        accepts_srv.fetch_add(1, Ordering::SeqCst);
        let _ = read_request_head(&mut sock2).await;
        sock2
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nconn2-req3",
            )
            .await
            .unwrap();
    });

    let client = TransportClient::new_http1(None, Duration::from_secs(5)).unwrap();

    let r1 = client.get(&format!("http://{addr}/p1")).await.unwrap();
    assert_eq!(r1.text(), "conn1-req1");
    let r2 = client.get(&format!("http://{addr}/p2")).await.unwrap();
    assert_eq!(r2.text(), "conn1-req2");
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "2nd keep-alive request must reuse pooled connection #1"
    );

    // Give FIN from server drop a moment to arrive so pooled socket is stale.
    tokio::time::sleep(Duration::from_millis(30)).await;
    let r3 = client.get(&format!("http://{addr}/p3")).await.unwrap();
    assert_eq!(r3.text(), "conn2-req3");
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        2,
        "3rd request must transparently recover on a fresh TCP connection"
    );

    server.abort();
}

#[tokio::test]
async fn http1_decodes_brotli_and_unsolicited_zstd_while_rejecting_unknown_encoding() {
    let valid_br = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fuzz_regressions/fuzz_encoding/valid_brotli_hello.bin"),
    )
    .unwrap();
    let lw_br = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fuzz_regressions/fuzz_encoding/brotli_large_window_25.bin"),
    )
    .unwrap();
    let zstd_payload = b"pleb synthetic zstd regression payload";
    let mut valid_zstd = Vec::with_capacity(zstd_payload.len() + 9);
    valid_zstd.extend_from_slice(&0xFD2F_B528u32.to_le_bytes());
    valid_zstd.extend_from_slice(&[0x00, 0x00]); // non-single-segment, 1 KiB window
    let blk_hdr = ((zstd_payload.len() as u32) << 3) | 1; // last=1, raw=0
    valid_zstd.extend_from_slice(&blk_hdr.to_le_bytes()[..3]);
    valid_zstd.extend_from_slice(zstd_payload);
    let mut oversized_zstd = Vec::with_capacity(10);
    oversized_zstd.extend_from_slice(&0xFD2F_B528u32.to_le_bytes());
    oversized_zstd.extend_from_slice(&[0x00, 0x70]); // 16 MiB window > 8 MiB cap
    oversized_zstd.extend_from_slice(&[0x01, 0x00, 0x00]); // empty last raw block

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let valid_br = valid_br.clone();
            let lw_br = lw_br.clone();
            let valid_zstd = valid_zstd.clone();
            let oversized_zstd = oversized_zstd.clone();
            tokio::spawn(async move {
                let req = read_request_head(&mut sock).await;
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                match path {
                    "/echo-ae" => {
                        let ae = req
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("accept-encoding")
                                    .then(|| v.trim().to_string())
                            })
                            .unwrap_or_default();
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            ae.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(ae.as_bytes()).await;
                    }
                    "/br-ok" => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: br\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            valid_br.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&valid_br).await;
                    }
                    "/br-large-window" => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: br\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            lw_br.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&lw_br).await;
                    }
                    "/br-corrupt" => {
                        let bad = b"not-a-valid-brotli-payload";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: br\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bad.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(bad).await;
                    }
                    "/zstd-ok" => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: zstd\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            valid_zstd.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&valid_zstd).await;
                    }
                    "/zstd-large-window" => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: zstd\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            oversized_zstd.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&oversized_zstd).await;
                    }
                    "/zstd-corrupt" => {
                        let bad = b"\x28\xb5\x2f\xfd\x00\x58\x19\x00\x00binary-compressed";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: zstd\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bad.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(bad).await;
                    }
                    _ => {
                        let fake_compressed = b"binary-compressed";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: lzma\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            fake_compressed.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(fake_compressed).await;
                    }
                }
            });
        }
    });

    let client = TransportClient::new_http1(None, Duration::from_secs(5)).unwrap();

    // 1. Negotiated Accept-Encoding stays gzip, deflate, br (unsolicited-only zstd until 1.1.0).
    let ae = client.get(&format!("http://{addr}/echo-ae")).await.unwrap();
    assert_eq!(ae.text(), "gzip, deflate, br");

    // 2. Valid Brotli response decodes cleanly.
    let br_ok = client.get(&format!("http://{addr}/br-ok")).await.unwrap();
    assert_eq!(br_ok.status, 200);
    assert_eq!(br_ok.text(), "pleb synthetic brotli regression payload");

    // 3. Large-window (>16 MiB) and corrupt Brotli responses fail closed (Decode -> Network).
    let br_lw = client
        .get(&format!("http://{addr}/br-large-window"))
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&br_lw),
        Some(TransportErrorKind::Network)
    );
    let br_bad = client
        .get(&format!("http://{addr}/br-corrupt"))
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&br_bad),
        Some(TransportErrorKind::Network)
    );

    // 4. Unsolicited valid zstd response decodes cleanly.
    let zstd_ok = client.get(&format!("http://{addr}/zstd-ok")).await.unwrap();
    assert_eq!(zstd_ok.status, 200);
    assert_eq!(zstd_ok.text(), "pleb synthetic zstd regression payload");

    // 5. Oversized-window (>8 MiB) and corrupt zstd responses fail closed (Decode -> Network).
    let zstd_lw = client
        .get(&format!("http://{addr}/zstd-large-window"))
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&zstd_lw),
        Some(TransportErrorKind::Network)
    );
    let zstd_bad = client
        .get(&format!("http://{addr}/zstd-corrupt"))
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&zstd_bad),
        Some(TransportErrorKind::Network)
    );

    // 6. Unknown encoding still fails closed with typed ProtocolMismatch.
    let err = client
        .get(&format!("http://{addr}/lzma"))
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&err),
        Some(TransportErrorKind::ProtocolMismatch),
        "expected typed ProtocolMismatch for Content-Encoding: lzma, got: {err:#}"
    );
    assert!(
        err.to_string().contains("unsupported Content-Encoding")
            && err.to_string().contains("lzma"),
        "unexpected error message: {err:#}"
    );

    server.abort();
}

#[tokio::test]
async fn http1_socks5h_proxy_sends_remote_domain_atyp_0x03_and_http_proxy_basic_auth() {
    // 1. SOCKS5h proxy verifies ATYP 0x03 (domain name) is forwarded to proxy without local DNS.
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    let target_srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = target.accept().await {
            let _ = read_request_head(&mut s).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nvia-socks5",
                )
                .await;
        }
    });

    let socks = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socks_addr = socks.local_addr().unwrap();
    let seen_domain = Arc::new(std::sync::Mutex::new(String::new()));
    let seen_domain_srv = Arc::clone(&seen_domain);
    let socks_srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = socks.accept().await {
            let mut greet = [0u8; 3];
            s.read_exact(&mut greet).await.unwrap();
            assert_eq!(greet[0], 0x05);
            s.write_all(&[0x05, 0x00]).await.unwrap();

            let mut hdr = [0u8; 4];
            s.read_exact(&mut hdr).await.unwrap();
            assert_eq!(hdr[3], 0x03, "socks5h must send ATYP=0x03 domain name");
            let mut len = [0u8; 1];
            s.read_exact(&mut len).await.unwrap();
            let mut host_buf = vec![0u8; len[0] as usize];
            s.read_exact(&mut host_buf).await.unwrap();
            *seen_domain_srv.lock().unwrap() = String::from_utf8_lossy(&host_buf).into_owned();
            let mut port_buf = [0u8; 2];
            s.read_exact(&mut port_buf).await.unwrap();
            let port = u16::from_be_bytes(port_buf);
            assert_eq!(port, target_port);

            let mut upstream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            let _ = tokio::io::copy_bidirectional(&mut s, &mut upstream).await;
        }
    });

    let socks_client = TransportClient::new_http1(
        Some(&format!("socks5h://{socks_addr}")),
        Duration::from_secs(5),
    )
    .unwrap();
    let resp = socks_client
        .get(&format!(
            "http://virtual-socks-host.invalid:{target_port}/ok"
        ))
        .await
        .unwrap();
    assert_eq!(resp.text(), "via-socks5");
    assert_eq!(
        seen_domain.lock().unwrap().as_str(),
        "virtual-socks-host.invalid"
    );

    // 2. HTTP proxy sends Proxy-Authorization: Basic header for credentialed proxy URLs.
    let http_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_proxy_addr = http_proxy.local_addr().unwrap();
    let seen_proxy_auth = Arc::new(std::sync::Mutex::new(String::new()));
    let seen_proxy_auth_srv = Arc::clone(&seen_proxy_auth);
    let http_proxy_srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = http_proxy.accept().await {
            let head = read_request_head(&mut s).await;
            if let Some(auth_line) = head
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("proxy-authorization:"))
            {
                *seen_proxy_auth_srv.lock().unwrap() = auth_line.to_string();
            }
            let _ = s
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 14\r\nConnection: close\r\n\r\nvia-http-proxy",
                )
                .await;
        }
    });

    let http_proxy_client = TransportClient::new_http1(
        Some(&format!("http://proxyuser:proxypass@{http_proxy_addr}")),
        Duration::from_secs(5),
    )
    .unwrap();
    let proxy_resp = http_proxy_client
        .get("http://origin.example/hello")
        .await
        .unwrap();
    assert_eq!(proxy_resp.text(), "via-http-proxy");
    assert!(
        seen_proxy_auth
            .lock()
            .unwrap()
            .contains("Basic cHJveHl1c2VyOnByb3h5cGFzcw=="),
        "expected Basic Proxy-Authorization header, got {:?}",
        seen_proxy_auth.lock().unwrap()
    );

    target_srv.abort();
    socks_srv.abort();
    http_proxy_srv.abort();
}
