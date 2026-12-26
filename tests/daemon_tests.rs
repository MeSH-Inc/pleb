#![cfg(unix)]

mod common;

use common::TempStateDir;
use pleb::context::{RuntimeConfig, RuntimeContext};
use pleb::daemon::{
    daemon_http_get, daemon_http_get_with_executable, daemon_ping, daemon_stop, lock_path,
    resolve_daemon_executable, run_daemon, socket_path, storage_key, DaemonResponseHeader,
    BUILD_ID, PROTOCOL_VERSION,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::Notify;

async fn wait_for_ping(dir: &Path) -> pleb::daemon::DaemonStatus {
    for _ in 0..80 {
        if let Some(status) = daemon_ping(dir).await {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for daemon ping at {}", dir.display());
}

#[derive(Default)]
struct SlowRequest {
    started: Notify,
    release: Notify,
}

async fn spawn_daemon_test_server() -> (String, Arc<SlowRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let slow = Arc::new(SlowRequest::default());
    let server_slow = Arc::clone(&slow);

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let slow = Arc::clone(&server_slow);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                match path {
                    "/fast-a" => {
                        let body = b"alpha";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(hdr.as_bytes()).await;
                        let _ = socket.write_all(body).await;
                    }
                    "/fast-b" => {
                        let body = b"beta";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(hdr.as_bytes()).await;
                        let _ = socket.write_all(body).await;
                    }
                    "/slow" => {
                        slow.started.notify_one();
                        slow.release.notified().await;
                        let _ = socket
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone")
                            .await;
                    }
                    _ => {
                        let _ = socket
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                }
            });
        }
    });

    (format!("http://{}", addr), slow)
}

#[tokio::test]
async fn daemon_concurrent_http_ping_during_slow_and_disconnect_cancel() {
    let (base, slow) = spawn_daemon_test_server().await;
    let dir = TempStateDir::new();
    let dir_clone = dir.path().to_path_buf();
    let handle =
        tokio::spawn(async move { run_daemon(dir_clone, Duration::from_secs(30), false).await });

    let init_status = wait_for_ping(dir.path()).await;
    assert_eq!(init_status.pid, std::process::id());
    assert_eq!(init_status.protocol_version, PROTOCOL_VERSION);
    assert_eq!(init_status.build_id, BUILD_ID);

    // Launch a slow HttpGet in the background and wait for it to reach the server.
    let dir_slow = dir.path().to_path_buf();
    let slow_url = format!("{base}/slow");
    let slow_task = tokio::spawn(async move {
        daemon_http_get(
            &dir_slow,
            None,
            Duration::from_secs(10),
            1024 * 1024,
            Duration::from_secs(30),
            false,
            &slow_url,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), slow.started.notified())
        .await
        .expect("slow request should reach mock server");

    // Ping must return immediately while slow request is active, reporting active_requests >= 1.
    let mid_ping = tokio::time::timeout(Duration::from_millis(400), daemon_ping(dir.path()))
        .await
        .expect("ping must not block on slow request")
        .expect("ping should succeed");
    assert!(mid_ping.active_requests >= 1);

    // Concurrent HttpGet requests succeed while slow request is in flight.
    let url_a = format!("{base}/fast-a");
    let url_b = format!("{base}/fast-b");
    let (r_a, r_b) = tokio::join!(
        daemon_http_get(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(30),
            false,
            &url_a,
        ),
        daemon_http_get(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(30),
            false,
            &url_b,
        ),
    );
    assert_eq!(r_a.unwrap().text(), "alpha");
    assert_eq!(r_b.unwrap().text(), "beta");

    // Abort the client holding the slow request (simulating client disconnect) -> server drops HttpGet.
    slow_task.abort();
    let _ = slow_task.await;

    let mut settled = false;
    for _ in 0..40 {
        if let Some(st) = daemon_ping(dir.path()).await {
            if st.active_requests == 0 {
                settled = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        settled,
        "active_requests should drop to 0 after client disconnect"
    );
    slow.release.notify_one();

    // --no-daemon refuses to run against a state_dir owned by a live daemon.
    let no_daemon_err = RuntimeContext::new(RuntimeConfig {
        state_dir: dir.path().to_path_buf(),
        use_daemon: false,
        ..Default::default()
    })
    .err()
    .expect("--no-daemon should fail when daemon owns state_dir");
    assert!(no_daemon_err.to_string().contains("daemon stop"));

    assert!(daemon_stop(dir.path()).await.unwrap());
    tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    assert!(!socket_path(dir.path()).exists());
    assert!(!daemon_stop(dir.path()).await.unwrap());
}

#[tokio::test]
async fn daemon_stop_leaves_socket_cleanup_to_the_server() {
    let state = TempStateDir::new();
    let socket = socket_path(state.path());
    let listener = UnixListener::bind(&socket).unwrap();
    let lock = std::fs::File::create_new(lock_path(state.path())).unwrap();
    lock.lock().unwrap();

    // A lock-holding daemon that disconnects before acknowledging shutdown
    // retains ownership of the listening socket.
    let disconnect = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut request = String::new();
        BufReader::new(stream)
            .read_line(&mut request)
            .await
            .unwrap();
        assert!(!request.is_empty());
        // Let the reactor deliver EOF before advancing the lock-release deadline.
        tokio::task::yield_now().await;
        tokio::time::pause();
    };
    let (stopped, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(daemon_stop(state.path()), disconnect)
    })
    .await
    .expect("daemon stop should send shutdown and handle the disconnect");
    tokio::time::resume();
    let error = stopped.unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    assert!(socket.exists());

    // The abandoned socket must also be left for a server that holds the lock.
    drop(listener);
    drop(lock);
    assert!(!daemon_stop(state.path()).await.unwrap());
    assert!(socket.exists());
}

#[tokio::test]
async fn daemon_stop_drains_active_request_and_reaps_detached_child() {
    let (base, slow) = spawn_daemon_test_server().await;
    let state = TempStateDir::new();
    let url = format!("{base}/slow");
    let request = daemon_http_get_with_executable(
        state.path(),
        None,
        Duration::from_secs(10),
        1024,
        Duration::from_secs(30),
        false,
        &url,
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    );
    let shutdown = async {
        tokio::time::timeout(Duration::from_secs(8), slow.started.notified())
            .await
            .expect("the detached daemon should start the upstream request");
        let status = daemon_ping(state.path()).await.unwrap();
        assert!(status.active_requests > 0);
        // The daemon unlinks its socket before draining outstanding requests.
        let release = async {
            let socket = socket_path(state.path());
            while socket.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(pleb::daemon::is_daemon_running(state.path()));
            slow.release.notify_one();
        };
        let (stopped, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(daemon_stop(state.path()), release)
        })
        .await
        .expect("shutdown should drain the request");
        assert!(stopped.unwrap());
        status.pid
    };
    let (response, pid) = tokio::join!(request, shutdown);
    assert_eq!(response.unwrap().text(), "done");
    assert!(!pleb::daemon::is_daemon_running(state.path()));
    assert!(!socket_path(state.path()).exists());

    let pid = libc::pid_t::try_from(pid).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            // Signal 0 checks process existence, including zombies, without signaling it.
            if unsafe { libc::kill(pid, 0) } == -1 {
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH)
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("detached daemon must be reaped by its parent");
}

#[tokio::test]
async fn daemon_proxy_partitioning_stop_restart_idle_and_legacy_cleanup() {
    let (base, _) = spawn_daemon_test_server().await;
    let dir = TempStateDir::new();

    // Seed legacy cef.sock and cef.lock to verify run_daemon cleans them up.
    let legacy_sock = dir.path().join("cef.sock");
    let legacy_lock = dir.path().join("cef.lock");
    std::fs::write(&legacy_sock, b"").unwrap();
    std::fs::write(&legacy_lock, b"").unwrap();

    let dir_clone = dir.path().to_path_buf();
    let handle =
        tokio::spawn(async move { run_daemon(dir_clone, Duration::from_secs(30), false).await });
    let _ = wait_for_ping(dir.path()).await;
    assert!(!legacy_sock.exists());
    assert!(!legacy_lock.exists());

    // Direct request creates data/direct; proxy key creates separate proxy-* slot directory.
    let direct = daemon_http_get(
        dir.path(),
        None,
        Duration::from_secs(5),
        1024 * 1024,
        Duration::from_secs(30),
        false,
        &format!("{base}/fast-a"),
    )
    .await
    .unwrap();
    assert_eq!(direct.text(), "alpha");

    let proxy = "http://127.0.0.1:9";
    let _ = daemon_http_get(
        dir.path(),
        Some(proxy),
        Duration::from_millis(500),
        1024 * 1024,
        Duration::from_secs(30),
        false,
        &format!("{base}/fast-a"),
    )
    .await;

    let ping = daemon_ping(dir.path()).await.unwrap();
    assert_eq!(ping.cronet_slots, 2);
    assert!(dir.path().join("data").join(storage_key(None)).exists());
    assert!(dir
        .path()
        .join("data")
        .join(storage_key(Some(proxy)))
        .exists());

    // Stop and immediately restart (testing 2s lock retry).
    assert!(daemon_stop(dir.path()).await.unwrap());
    let _ = handle.await;

    let dir_idle = dir.path().to_path_buf();
    let handle2 =
        tokio::spawn(async move { run_daemon(dir_idle, Duration::from_millis(250), false).await });
    let _ = wait_for_ping(dir.path()).await;
    tokio::time::timeout(Duration::from_secs(3), handle2)
        .await
        .expect("daemon should exit after idle timeout")
        .unwrap()
        .unwrap();
    assert!(!socket_path(dir.path()).exists());
}

#[tokio::test]
async fn daemon_restarts_automatically_on_build_id_mismatch() {
    let (base, _) = spawn_daemon_test_server().await;
    let dir = TempStateDir::new();
    let sock = socket_path(dir.path());

    // Create a mock daemon listener returning a stale build_id and recording Shutdown.
    let listener = UnixListener::bind(&sock).unwrap();
    let lp = lock_path(dir.path());
    let _lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lp)
        .unwrap();

    let saw_shutdown = Arc::new(AtomicUsize::new(0));
    let saw_shutdown_c = Arc::clone(&saw_shutdown);
    let sock_c = sock.clone();

    let mock_task = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            if val["op"] == "shutdown" {
                saw_shutdown_c.fetch_add(1, Ordering::AcqRel);
                let mut hdr = DaemonResponseHeader::ok_empty();
                hdr.build_id = "stale-build-id".to_string();
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
                drop(listener);
                let _ = std::fs::remove_file(&sock_c);
                break;
            } else {
                let mut hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
                hdr.build_id = "stale-build-id".to_string();
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
            }
        }
    });

    // Drop mock lock when mock_task shuts down; pass explicit CARGO_BIN_EXE_pleb path.
    drop(_lock);

    let resp = daemon_http_get_with_executable(
        dir.path(),
        None,
        Duration::from_secs(5),
        1024 * 1024,
        Duration::from_secs(5),
        false,
        &format!("{base}/fast-a"),
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap();

    assert_eq!(saw_shutdown.load(Ordering::Acquire), 1);
    assert_eq!(resp.text(), "alpha");

    let _ = mock_task.await;
    let _ = daemon_stop(dir.path()).await;
}

#[test]
fn resolve_daemon_executable_rejects_cargo_test_runner_and_accepts_override() {
    let explicit = Path::new(env!("CARGO_BIN_EXE_pleb"));
    assert_eq!(resolve_daemon_executable(Some(explicit)).unwrap(), explicit);

    if std::env::var_os("PLEB_DAEMON_EXECUTABLE").is_none() {
        let err = resolve_daemon_executable(None)
            .expect_err("Cargo test runner under deps/ must not be spawned as daemon");
        assert!(err.to_string().contains("PLEB_DAEMON_EXECUTABLE"));
    }
}

#[tokio::test]
async fn run_daemon_exits_immediately_when_live_daemon_responds_to_ping() {
    let dir = TempStateDir::new();
    let dir_clone = dir.path().to_path_buf();
    let handle =
        tokio::spawn(async move { run_daemon(dir_clone, Duration::from_secs(30), false).await });
    let _ = wait_for_ping(dir.path()).await;

    let started = Instant::now();
    run_daemon(dir.path().to_path_buf(), Duration::from_secs(30), false)
        .await
        .expect("second concurrent run_daemon should exit cleanly");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "second run_daemon spun for {:?} instead of exiting immediately on live ping",
        started.elapsed()
    );

    assert!(daemon_stop(dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn daemon_round_trips_structured_transport_error_kinds() {
    use pleb::transport::cef::{CefProtocolError, CefTimeoutError};
    use pleb::transport::{
        is_retryable_network_error, ResponseTooLargeError, TransportError, TransportErrorKind,
    };

    let dir = TempStateDir::new();
    let sock = socket_path(dir.path());
    let listener = UnixListener::bind(&sock).unwrap();

    let cases: Vec<(TransportErrorKind, Option<usize>, bool)> = vec![
        (TransportErrorKind::LoadError, None, false),
        (TransportErrorKind::InvalidSelector, None, false),
        (TransportErrorKind::Canceled, None, false),
        (TransportErrorKind::Network, None, false),
        (TransportErrorKind::Network, None, true),
        (TransportErrorKind::Timeout, None, false),
        (TransportErrorKind::ProtocolMismatch, None, false),
        (TransportErrorKind::RedirectBlocked, None, false),
        (TransportErrorKind::ResponseTooLarge, Some(4096), false),
    ];

    let cef_cases = vec![
        (TransportErrorKind::Timeout, None, false),
        (TransportErrorKind::ProtocolMismatch, None, false),
    ];

    let server_cases = cases.clone();
    let server_cef_cases = cef_cases.clone();
    let server = tokio::spawn(async move {
        for (kind, limit, retryable) in server_cases.into_iter().chain(server_cef_cases) {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let hdr = DaemonResponseHeader::err("structured failure", Some(kind), limit)
                .with_retryable(retryable);
            let mut enc = serde_json::to_string(&hdr).unwrap();
            enc.push('\n');
            write_half.write_all(enc.as_bytes()).await.unwrap();
            write_half.flush().await.unwrap();
        }
    });

    for (kind, limit, retryable) in cases {
        let err = daemon_http_get_with_executable(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(5),
            false,
            "http://127.0.0.1/err",
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .unwrap_err();

        match kind {
            TransportErrorKind::ResponseTooLarge => {
                let rtl = err
                    .downcast_ref::<ResponseTooLargeError>()
                    .expect("expected ResponseTooLargeError");
                assert_eq!(rtl.limit_bytes, limit.unwrap());
            }
            other => {
                assert!(
                    !err.is::<CefTimeoutError>() && !err.is::<CefProtocolError>(),
                    "HTTP daemon errors must not be wrapped in CEF-specific error types: {err:?}"
                );
                let te = err
                    .downcast_ref::<TransportError>()
                    .expect("expected TransportError");
                assert_eq!(te.kind, other);
                assert_eq!(te.retryable, retryable);
                assert_eq!(
                    is_retryable_network_error(&err),
                    other == TransportErrorKind::Network && retryable
                );
            }
        }
    }

    for (kind, _, _) in cef_cases {
        let err = pleb::daemon::client::daemon_cef_render_with_executable(
            dir.path(),
            None,
            Duration::from_secs(5),
            Duration::from_secs(5),
            false,
            "http://127.0.0.1/err",
            &pleb::transport::cef::CefRenderOptions::default(),
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .unwrap_err();

        match kind {
            TransportErrorKind::Timeout => assert!(err.is::<CefTimeoutError>()),
            TransportErrorKind::ProtocolMismatch => assert!(err.is::<CefProtocolError>()),
            other => panic!("unexpected CEF case {other:?}"),
        }
    }

    server.await.unwrap();
}

mod ast_error_gate {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use syn::visit::{self, Visit};
    use syn::{Attribute, Expr, ExprMethodCall, ImplItem, Item, Stmt, TraitItem};

    fn consume_cfg_meta(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<()> {
        if meta.input.peek(syn::token::Paren) {
            meta.parse_nested_meta(|nested| consume_cfg_meta(&nested))
        } else if meta.input.peek(syn::Token![=]) {
            let _ = meta.value()?.parse::<syn::Expr>()?;
            Ok(())
        } else {
            Ok(())
        }
    }

    fn cfg_meta_is_test_only(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<bool> {
        if meta.path.is_ident("test") {
            return Ok(true);
        }
        if meta.path.is_ident("all") {
            let mut has_test = false;
            meta.parse_nested_meta(|nested| {
                if cfg_meta_is_test_only(&nested)? {
                    has_test = true;
                }
                Ok(())
            })?;
            return Ok(has_test);
        }
        // Never skip `not(test)` or `any(test, ...)` because both compile in non-test builds.
        consume_cfg_meta(meta)?;
        Ok(false)
    }

    fn has_cfg_test_attr(attrs: &[Attribute]) -> bool {
        attrs.iter().any(|attr| {
            if !attr.path().is_ident("cfg") {
                return false;
            }
            let mut is_test_only = false;
            let _ = attr.parse_nested_meta(|meta| {
                if cfg_meta_is_test_only(&meta)? {
                    is_test_only = true;
                }
                Ok(())
            });
            is_test_only
        })
    }

    fn item_attrs(item: &Item) -> Option<&[Attribute]> {
        match item {
            Item::Const(i) => Some(&i.attrs),
            Item::Enum(i) => Some(&i.attrs),
            Item::ExternCrate(i) => Some(&i.attrs),
            Item::Fn(i) => Some(&i.attrs),
            Item::ForeignMod(i) => Some(&i.attrs),
            Item::Impl(i) => Some(&i.attrs),
            Item::Macro(i) => Some(&i.attrs),
            Item::Mod(i) => Some(&i.attrs),
            Item::Static(i) => Some(&i.attrs),
            Item::Struct(i) => Some(&i.attrs),
            Item::Trait(i) => Some(&i.attrs),
            Item::TraitAlias(i) => Some(&i.attrs),
            Item::Type(i) => Some(&i.attrs),
            Item::Union(i) => Some(&i.attrs),
            Item::Use(i) => Some(&i.attrs),
            _ => None,
        }
    }

    fn impl_item_attrs(item: &ImplItem) -> Option<&[Attribute]> {
        match item {
            ImplItem::Const(i) => Some(&i.attrs),
            ImplItem::Fn(i) => Some(&i.attrs),
            ImplItem::Type(i) => Some(&i.attrs),
            ImplItem::Macro(i) => Some(&i.attrs),
            _ => None,
        }
    }

    fn trait_item_attrs(item: &TraitItem) -> Option<&[Attribute]> {
        match item {
            TraitItem::Const(i) => Some(&i.attrs),
            TraitItem::Fn(i) => Some(&i.attrs),
            TraitItem::Type(i) => Some(&i.attrs),
            TraitItem::Macro(i) => Some(&i.attrs),
            _ => None,
        }
    }

    fn expr_attrs(expr: &Expr) -> Option<&[Attribute]> {
        match expr {
            Expr::Array(e) => Some(&e.attrs),
            Expr::Assign(e) => Some(&e.attrs),
            Expr::Async(e) => Some(&e.attrs),
            Expr::Await(e) => Some(&e.attrs),
            Expr::Binary(e) => Some(&e.attrs),
            Expr::Block(e) => Some(&e.attrs),
            Expr::Break(e) => Some(&e.attrs),
            Expr::Call(e) => Some(&e.attrs),
            Expr::Cast(e) => Some(&e.attrs),
            Expr::Closure(e) => Some(&e.attrs),
            Expr::Const(e) => Some(&e.attrs),
            Expr::Continue(e) => Some(&e.attrs),
            Expr::Field(e) => Some(&e.attrs),
            Expr::ForLoop(e) => Some(&e.attrs),
            Expr::Group(e) => Some(&e.attrs),
            Expr::If(e) => Some(&e.attrs),
            Expr::Index(e) => Some(&e.attrs),
            Expr::Infer(e) => Some(&e.attrs),
            Expr::Let(e) => Some(&e.attrs),
            Expr::Lit(e) => Some(&e.attrs),
            Expr::Loop(e) => Some(&e.attrs),
            Expr::Macro(e) => Some(&e.attrs),
            Expr::Match(e) => Some(&e.attrs),
            Expr::MethodCall(e) => Some(&e.attrs),
            Expr::Paren(e) => Some(&e.attrs),
            Expr::Path(e) => Some(&e.attrs),
            Expr::Range(e) => Some(&e.attrs),
            Expr::RawAddr(e) => Some(&e.attrs),
            Expr::Reference(e) => Some(&e.attrs),
            Expr::Repeat(e) => Some(&e.attrs),
            Expr::Return(e) => Some(&e.attrs),
            Expr::Struct(e) => Some(&e.attrs),
            Expr::Try(e) => Some(&e.attrs),
            Expr::TryBlock(e) => Some(&e.attrs),
            Expr::Tuple(e) => Some(&e.attrs),
            Expr::Unary(e) => Some(&e.attrs),
            Expr::Unsafe(e) => Some(&e.attrs),
            Expr::While(e) => Some(&e.attrs),
            Expr::Yield(e) => Some(&e.attrs),
            _ => None,
        }
    }

    fn peel_string_transforms(mut expr: &Expr) -> &Expr {
        loop {
            match expr {
                Expr::Paren(p) => expr = &p.expr,
                Expr::Group(g) => expr = &g.expr,
                Expr::Reference(r) => expr = &r.expr,
                Expr::MethodCall(mc)
                    if matches!(
                        mc.method.to_string().as_str(),
                        "as_str"
                            | "as_deref"
                            | "trim"
                            | "trim_start"
                            | "trim_end"
                            | "to_lowercase"
                            | "to_ascii_lowercase"
                            | "to_uppercase"
                            | "to_ascii_uppercase"
                    ) =>
                {
                    expr = &mc.receiver;
                }
                _ => return expr,
            }
        }
    }

    fn is_error_like_ident(name: &str) -> bool {
        matches!(
            name,
            "err" | "error" | "msg" | "err_msg" | "error_msg" | "error_text"
        )
    }

    fn classify_untyped_error_receiver(
        expr: &Expr,
        error_string_vars: &HashSet<String>,
    ) -> Option<&'static str> {
        match peel_string_transforms(expr) {
            Expr::MethodCall(mc) if mc.method == "to_string" => Some(".to_string()"),
            Expr::Field(field) => match &field.member {
                syn::Member::Named(ident) if ident == "message" => Some(".message"),
                _ => None,
            },
            Expr::Macro(m) if m.mac.path.is_ident("format") => Some("format!(...)"),
            Expr::Path(p) => p.path.get_ident().and_then(|ident| {
                let s = ident.to_string();
                if is_error_like_ident(&s) {
                    Some("error/msg variable")
                } else if error_string_vars.contains(&s) {
                    Some("error-derived local string")
                } else {
                    None
                }
            }),
            _ => None,
        }
    }

    fn is_error_string_init(expr: &Expr, error_string_vars: &HashSet<String>) -> bool {
        match peel_string_transforms(expr) {
            Expr::MethodCall(mc) if mc.method == "to_string" => {
                matches!(
                    peel_string_transforms(&mc.receiver),
                    Expr::Path(p)
                        if p.path
                            .get_ident()
                            .is_some_and(|id| {
                                let name = id.to_string();
                                is_error_like_ident(&name) || matches!(name.as_str(), "e" | "te")
                            })
                )
            }
            Expr::Field(field) => {
                matches!(&field.member, syn::Member::Named(ident) if ident == "message")
            }
            Expr::Path(p) => p
                .path
                .get_ident()
                .is_some_and(|id| error_string_vars.contains(&id.to_string())),
            _ => false,
        }
    }

    struct UntypedErrorMatchVisitor<'a> {
        label: &'a str,
        fn_stack: Vec<String>,
        scope_vars: Vec<HashSet<String>>,
        violations: Vec<String>,
    }

    impl<'a> UntypedErrorMatchVisitor<'a> {
        fn new(label: &'a str) -> Self {
            Self {
                label,
                fn_stack: Vec::new(),
                scope_vars: vec![HashSet::new()],
                violations: Vec::new(),
            }
        }

        fn current_error_vars(&self) -> HashSet<String> {
            let mut merged = HashSet::new();
            for scope in &self.scope_vars {
                merged.extend(scope.iter().cloned());
            }
            merged
        }
    }

    impl<'ast> Visit<'ast> for UntypedErrorMatchVisitor<'_> {
        fn visit_file(&mut self, file: &'ast syn::File) {
            if has_cfg_test_attr(&file.attrs) {
                return;
            }
            visit::visit_file(self, file);
        }

        fn visit_item(&mut self, item: &'ast Item) {
            if item_attrs(item).is_some_and(has_cfg_test_attr) {
                return;
            }
            if let Item::Fn(f) = item {
                self.fn_stack.push(f.sig.ident.to_string());
                self.scope_vars.push(HashSet::new());
                visit::visit_item_fn(self, f);
                self.scope_vars.pop();
                self.fn_stack.pop();
                return;
            }
            visit::visit_item(self, item);
        }

        fn visit_impl_item(&mut self, item: &'ast ImplItem) {
            if impl_item_attrs(item).is_some_and(has_cfg_test_attr) {
                return;
            }
            if let ImplItem::Fn(f) = item {
                self.fn_stack.push(f.sig.ident.to_string());
                self.scope_vars.push(HashSet::new());
                visit::visit_impl_item_fn(self, f);
                self.scope_vars.pop();
                self.fn_stack.pop();
                return;
            }
            visit::visit_impl_item(self, item);
        }

        fn visit_trait_item(&mut self, item: &'ast TraitItem) {
            if trait_item_attrs(item).is_some_and(has_cfg_test_attr) {
                return;
            }
            visit::visit_trait_item(self, item);
        }

        fn visit_stmt(&mut self, stmt: &'ast Stmt) {
            let attrs = match stmt {
                Stmt::Local(l) => Some(l.attrs.as_slice()),
                Stmt::Item(i) => item_attrs(i),
                Stmt::Expr(e, _) => expr_attrs(e),
                Stmt::Macro(m) => Some(m.attrs.as_slice()),
            };
            if attrs.is_some_and(has_cfg_test_attr) {
                return;
            }
            if let Stmt::Local(local) = stmt {
                if let Some(init) = &local.init {
                    let current = self.current_error_vars();
                    if is_error_string_init(&init.expr, &current) {
                        if let syn::Pat::Ident(pat_ident) = &local.pat {
                            if let Some(top) = self.scope_vars.last_mut() {
                                top.insert(pat_ident.ident.to_string());
                            }
                        }
                    }
                }
            }
            visit::visit_stmt(self, stmt);
        }

        fn visit_block(&mut self, block: &'ast syn::Block) {
            self.scope_vars.push(HashSet::new());
            visit::visit_block(self, block);
            self.scope_vars.pop();
        }

        fn visit_arm(&mut self, arm: &'ast syn::Arm) {
            if has_cfg_test_attr(&arm.attrs) {
                return;
            }
            visit::visit_arm(self, arm);
        }

        fn visit_expr(&mut self, expr: &'ast Expr) {
            if expr_attrs(expr).is_some_and(has_cfg_test_attr) {
                return;
            }
            visit::visit_expr(self, expr);
        }

        fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
            if has_cfg_test_attr(&call.attrs) {
                return;
            }
            let method = call.method.to_string();
            if matches!(method.as_str(), "contains" | "starts_with" | "ends_with") {
                let current = self.current_error_vars();
                if let Some(kind) = classify_untyped_error_receiver(&call.receiver, &current) {
                    let fn_ctx = self
                        .fn_stack
                        .last()
                        .map(String::as_str)
                        .unwrap_or("<top-level>");
                    self.violations.push(format!(
                        "{}: fn {fn_ctx}: untyped error string match `.{method}(...)` on {kind}",
                        self.label
                    ));
                }
            }
            visit::visit_expr_method_call(self, call);
        }
    }

    pub fn scan_source_str(label: &str, src: &str) -> Vec<String> {
        let parsed = syn::parse_file(src)
            .unwrap_or_else(|err| panic!("failed to parse Rust AST for {label}: {err}"));
        let mut visitor = UntypedErrorMatchVisitor::new(label);
        visitor.visit_file(&parsed);
        visitor.violations
    }

    fn collect_out_of_line_cfg_test_mods(
        file_path: &Path,
        items: &[Item],
        out_files: &mut HashSet<PathBuf>,
        out_dirs: &mut HashSet<PathBuf>,
    ) {
        let parent = file_path.parent().unwrap_or_else(|| Path::new(""));
        let stem = file_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let child_root = if matches!(stem, "mod" | "lib" | "main") {
            parent.to_path_buf()
        } else {
            parent.join(stem)
        };
        for item in items {
            let Item::Mod(m) = item else {
                continue;
            };
            if let Some((_, inner)) = &m.content {
                if !has_cfg_test_attr(&m.attrs) {
                    collect_out_of_line_cfg_test_mods(file_path, inner, out_files, out_dirs);
                }
            } else if has_cfg_test_attr(&m.attrs) {
                let mut explicit_path = None;
                for attr in &m.attrs {
                    if attr.path().is_ident("path") {
                        if let Ok(syn::MetaNameValue {
                            value:
                                Expr::Lit(syn::ExprLit {
                                    lit: syn::Lit::Str(lit),
                                    ..
                                }),
                            ..
                        }) = attr.meta.require_name_value()
                        {
                            explicit_path = Some(parent.join(lit.value()));
                        }
                    }
                }
                if let Some(p) = explicit_path {
                    out_files.insert(p);
                } else {
                    let mod_name = m.ident.to_string();
                    out_files.insert(child_root.join(format!("{mod_name}.rs")));
                    let mod_dir = child_root.join(&mod_name);
                    out_files.insert(mod_dir.join("mod.rs"));
                    out_dirs.insert(mod_dir);
                }
            }
        }
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    pub fn scan_directories(dirs: &[PathBuf]) -> Vec<String> {
        let mut rs_files = Vec::new();
        for dir in dirs {
            collect_rs_files(dir, &mut rs_files);
        }

        let mut cfg_test_files = HashSet::new();
        let mut cfg_test_dirs = HashSet::new();
        let mut parsed_files = Vec::with_capacity(rs_files.len());
        for path in rs_files {
            let src = std::fs::read_to_string(&path).unwrap();
            let parsed = syn::parse_file(&src)
                .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()));
            collect_out_of_line_cfg_test_mods(
                &path,
                &parsed.items,
                &mut cfg_test_files,
                &mut cfg_test_dirs,
            );
            parsed_files.push((path, parsed));
        }

        let mut violations = Vec::new();
        for (path, parsed) in parsed_files {
            if cfg_test_files.contains(&path)
                || cfg_test_dirs.iter().any(|dir| path.starts_with(dir))
            {
                continue;
            }
            let label = path.display().to_string();
            let mut visitor = UntypedErrorMatchVisitor::new(&label);
            visitor.visit_file(&parsed);
            violations.extend(visitor.violations);
        }
        violations
    }
}

#[test]
fn adversarial_zero_untyped_error_matches_in_transport_and_daemon() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let dirs = [
        manifest.join("src/transport"),
        manifest.join("src/daemon"),
        manifest.join("src/fetch/acquire"),
        manifest.join("src/mcp"),
    ];
    let violations = ast_error_gate::scan_directories(&dirs);
    assert!(
        violations.is_empty(),
        "untyped_error_matches must be 0 across src/transport, src/daemon, src/fetch/acquire, and src/mcp:\n{}",
        violations.join("\n")
    );
}

#[test]
fn ast_error_gate_catches_violations_after_inline_cfg_test_and_allows_test_only_items() {
    // Positive fixture: production items AFTER an inline `#[cfg(test)]` helper/module MUST still
    // be scanned (the old string splitter stopped at the first `#[cfg(test)]`).
    let positive_fixture = r#"
        #[cfg(test)]
        mod inline_test_helper {
            fn allowed_in_test(err: &anyhow::Error) -> bool {
                err.to_string().contains("ignored inside cfg(test)")
            }
        }

        #[cfg(test)]
        fn inline_test_fn(msg: &str) -> bool {
            msg.starts_with("allowed in test fn")
        }

        fn prod_after_inline_cfg_test(err: &anyhow::Error, te: &FakeErr, msg: &str) -> bool {
            let a = err.to_string().contains("timed out");
            let b = err
                .to_string()
                .to_ascii_lowercase()
                .starts_with("timeout");
            let c = te.message.ends_with("reset");
            let d = msg.starts_with("403");
            let captured = err.to_string();
            let e = captured.contains("broken pipe");
            a || b || c || d || e
        }

        #[cfg(not(test))]
        fn prod_not_test(error: &str) -> bool {
            error.starts_with("connection refused")
        }

        #[cfg(any(test, feature = "cronet"))]
        fn prod_any_cfg(err: &anyhow::Error) -> bool {
            err.to_string().ends_with("eof")
        }
    "#;
    let positive_hits = ast_error_gate::scan_source_str("positive_fixture.rs", positive_fixture);
    assert_eq!(
        positive_hits.len(),
        7,
        "expected all 7 production violations after inline #[cfg(test)] to be caught, got:\n{}",
        positive_hits.join("\n")
    );
    assert!(positive_hits
        .iter()
        .any(|v| v.contains("fn prod_after_inline_cfg_test") && v.contains(".contains(")));
    assert!(positive_hits
        .iter()
        .any(|v| v.contains("fn prod_after_inline_cfg_test") && v.contains(".starts_with(")));
    assert!(positive_hits
        .iter()
        .any(|v| v.contains("fn prod_after_inline_cfg_test") && v.contains(".message")));
    assert!(positive_hits
        .iter()
        .any(|v| v.contains("fn prod_after_inline_cfg_test")
            && v.contains("error-derived local string")));
    assert!(positive_hits.iter().any(|v| v.contains("fn prod_not_test")));
    assert!(positive_hits.iter().any(|v| v.contains("fn prod_any_cfg")));

    // Negative fixture: test-only items (`#[cfg(test)]`, `#[cfg(all(unix, test))]`), comments,
    // string literals, and typed downcasts after inline `#[cfg(test)]` must produce 0 violations.
    let negative_fixture = r#"
        #[cfg(test)]
        fn helper_before_prod(err: &anyhow::Error) {
            assert!(err.to_string().contains("allowed"));
        }

        #[cfg(all(unix, feature = "cronet", test))]
        fn unix_test_only(err: &anyhow::Error) {
            assert!(err.to_string().starts_with("allowed"));
        }

        fn clean_prod_after_cfg_test(err: &anyhow::Error, url: &str) -> bool {
            // Comment mentioning err.to_string().contains("timeout") must be ignored.
            let literal = ".to_string().contains(\"timeout\")";
            let _ = literal;
            url.starts_with("https://") && err.is::<std::io::Error>()
        }
    "#;
    let negative_hits = ast_error_gate::scan_source_str("negative_fixture.rs", negative_fixture);
    assert!(
        negative_hits.is_empty(),
        "expected 0 violations on clean negative fixture, got:\n{}",
        negative_hits.join("\n")
    );
}

#[test]
fn behavioral_error_string_invariance_direct_path() {
    use pleb::arguments::Surface;
    use pleb::fetch::{fetch_error_advice, FetchError};
    use pleb::transport::{
        is_retryable_network_error, transport_error_kind, TransportError, TransportErrorKind,
    };

    let all_kinds = [
        TransportErrorKind::Timeout,
        TransportErrorKind::LoadError,
        TransportErrorKind::InvalidSelector,
        TransportErrorKind::ResponseTooLarge,
        TransportErrorKind::Canceled,
        TransportErrorKind::ProtocolMismatch,
        TransportErrorKind::RedirectBlocked,
        TransportErrorKind::PublicCaptureDisallowed,
        TransportErrorKind::ChallengeBlocked,
        TransportErrorKind::Network,
    ];
    let msg_a = "opaque-diagnostic-alpha-111";
    let msg_b = "timed out: 403 captcha challenge blocked redirect protocol mismatch invalid selector response too large";

    for kind in all_kinds {
        for retryable in [false, true] {
            let err_a =
                anyhow::Error::new(TransportError::new(kind, msg_a).with_retryable(retryable));
            let err_b =
                anyhow::Error::new(TransportError::new(kind, msg_b).with_retryable(retryable));

            assert_eq!(transport_error_kind(&err_a), Some(kind));
            assert_eq!(transport_error_kind(&err_b), Some(kind));
            assert_eq!(
                is_retryable_network_error(&err_a),
                is_retryable_network_error(&err_b),
                "retryability drifted on message mutation for {kind:?} (retryable={retryable})"
            );
            assert_eq!(
                is_retryable_network_error(&err_a),
                kind == TransportErrorKind::Network && retryable
            );

            let fetch_a = FetchError::Transport(err_a);
            let fetch_b = FetchError::Transport(err_b);
            assert_eq!(
                fetch_a.exit_code(),
                fetch_b.exit_code(),
                "CLI exit code drifted on message mutation for {kind:?}"
            );
            assert_eq!(
                fetch_a.kind(),
                fetch_b.kind(),
                "JSON error kind drifted on message mutation for {kind:?}"
            );
            assert_eq!(
                fetch_error_advice(&fetch_a, false, Surface::CliFetch),
                fetch_error_advice(&fetch_b, false, Surface::CliFetch),
                "CLI advice drifted on message mutation for {kind:?}"
            );
            assert_eq!(
                fetch_error_advice(&fetch_a, false, Surface::McpFetch),
                fetch_error_advice(&fetch_b, false, Surface::McpFetch),
                "MCP advice drifted on message mutation for {kind:?}"
            );
        }
    }
}

#[tokio::test]
async fn behavioral_error_string_invariance_daemon_rpc_cli_and_mcp() {
    use pleb::arguments::Surface;
    use pleb::fetch::{fetch_error_advice, FetchError};
    use pleb::policy::BlockReason;
    use pleb::transport::{is_retryable_network_error, transport_error_kind, TransportErrorKind};
    use std::process::Stdio;
    use std::sync::Mutex;

    const MSG_A: &str = "opaque-daemon-diagnostic-alpha-42";
    const MSG_B: &str = "timed out: 403 captcha challenge blocked redirect protocol mismatch invalid selector response too large";

    fn build_daemon_err_header(
        kind: TransportErrorKind,
        msg: &str,
        retryable: bool,
    ) -> DaemonResponseHeader {
        let limit = (kind == TransportErrorKind::ResponseTooLarge).then_some(4096);
        let mut hdr = DaemonResponseHeader::err(msg, Some(kind), limit).with_retryable(retryable);
        if kind == TransportErrorKind::ChallengeBlocked {
            hdr.final_url = Some("http://127.0.0.1:9/invariance".to_string());
            hdr.status_code = Some(403);
            hdr.block_reason = Some(BlockReason::BotChallenge);
        }
        hdr
    }

    #[derive(Clone)]
    struct ScriptedErr {
        kind: TransportErrorKind,
        msg: &'static str,
        retryable: bool,
    }

    let dir = TempStateDir::new();
    let sock = socket_path(dir.path());
    let listener = UnixListener::bind(&sock).unwrap();

    let scripted: Arc<Mutex<ScriptedErr>> = Arc::new(Mutex::new(ScriptedErr {
        kind: TransportErrorKind::Network,
        msg: MSG_A,
        retryable: false,
    }));
    let scripted_srv = Arc::clone(&scripted);
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let scripted_conn = Arc::clone(&scripted_srv);
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let hdr = if line.contains("\"Ping\"") {
                    DaemonResponseHeader::ok_empty()
                } else {
                    let s = scripted_conn.lock().unwrap().clone();
                    build_daemon_err_header(s.kind, s.msg, s.retryable)
                };
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
            });
        }
    });

    // 1. Daemon RPC invariance across every TransportErrorKind variant.
    let rpc_cases = [
        (TransportErrorKind::Timeout, false),
        (TransportErrorKind::LoadError, false),
        (TransportErrorKind::InvalidSelector, false),
        (TransportErrorKind::ResponseTooLarge, false),
        (TransportErrorKind::Canceled, false),
        (TransportErrorKind::ProtocolMismatch, false),
        (TransportErrorKind::RedirectBlocked, false),
        (TransportErrorKind::PublicCaptureDisallowed, false),
        (TransportErrorKind::ChallengeBlocked, false),
        (TransportErrorKind::Network, false),
        (TransportErrorKind::Network, true),
    ];

    for (kind, retryable) in rpc_cases {
        *scripted.lock().unwrap() = ScriptedErr {
            kind,
            msg: MSG_A,
            retryable,
        };
        let err_a = daemon_http_get_with_executable(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(5),
            false,
            "http://127.0.0.1:9/invariance",
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .unwrap_err();

        *scripted.lock().unwrap() = ScriptedErr {
            kind,
            msg: MSG_B,
            retryable,
        };
        let err_b = daemon_http_get_with_executable(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(5),
            false,
            "http://127.0.0.1:9/invariance",
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .unwrap_err();

        assert_eq!(transport_error_kind(&err_a), Some(kind));
        assert_eq!(transport_error_kind(&err_b), Some(kind));
        assert_eq!(
            is_retryable_network_error(&err_a),
            is_retryable_network_error(&err_b),
            "daemon retryability drifted on message mutation for {kind:?}"
        );
        let fetch_a = FetchError::Transport(err_a);
        let fetch_b = FetchError::Transport(err_b);
        assert_eq!(fetch_a.exit_code(), fetch_b.exit_code());
        assert_eq!(fetch_a.kind(), fetch_b.kind());
        assert_eq!(
            fetch_error_advice(&fetch_a, false, Surface::CliFetch),
            fetch_error_advice(&fetch_b, false, Surface::CliFetch)
        );
        assert_eq!(
            fetch_error_advice(&fetch_a, false, Surface::McpFetch),
            fetch_error_advice(&fetch_b, false, Surface::McpFetch)
        );
    }

    // 2. End-to-end CLI (`pleb fetch --json`) + MCP (`pleb mcp` -> `pleb_fetch`) behavioral
    //    invariance over daemon.sock when mutating diagnostic strings.
    let e2e_kinds = [
        TransportErrorKind::Timeout,
        TransportErrorKind::Network,
        TransportErrorKind::ResponseTooLarge,
        TransportErrorKind::RedirectBlocked,
        TransportErrorKind::ProtocolMismatch,
        TransportErrorKind::InvalidSelector,
        TransportErrorKind::ChallengeBlocked,
    ];

    let run_cli_fetch = |state_dir: PathBuf| async move {
        let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_pleb"))
            .args([
                "--state-dir",
                state_dir.to_str().unwrap(),
                "fetch",
                "--render",
                "cronet",
                "--no-cache",
                "--json",
                "http://127.0.0.1:9/invariance",
            ])
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_DAEMON_EXECUTABLE", env!("CARGO_BIN_EXE_pleb"))
            .output()
            .await
            .expect("spawn pleb fetch");
        let code = out.status.code().expect("exit code");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let json: serde_json::Value = serde_json::from_str(stderr.trim()).unwrap_or_else(|e| {
            panic!(
                "expected JSON CLI error on stderr, got {stderr:?} (stdout={:?}): {e}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
        (
            code,
            json["kind"].as_str().unwrap_or("").to_string(),
            json["block_reason"].clone(),
            json["hint"].clone(),
        )
    };

    let run_mcp_fetch = |state_dir: PathBuf| async move {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_pleb"))
            .args(["--state-dir", state_dir.to_str().unwrap(), "mcp"])
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_DAEMON_EXECUTABLE", env!("CARGO_BIN_EXE_pleb"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn pleb mcp");
        let mut stdin = child.stdin.take().unwrap();
        let reqs = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"invariance","version":"1"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"pleb_fetch","arguments":{"url":"http://127.0.0.1:9/invariance","render":"cronet","no_cache":true}}}"#,
            "\n"
        );
        stdin.write_all(reqs.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
        drop(stdin);

        let out = child.wait_with_output().await.expect("wait pleb mcp");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let call_resp = stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["id"] == 2)
            .unwrap_or_else(|| panic!("missing MCP tools/call response in stdout: {stdout:?}"));
        let result = &call_resp["result"];
        assert_eq!(
            result["isError"], true,
            "expected MCP tool error: {call_resp}"
        );
        let sc = &result["structuredContent"];
        (
            sc["kind"].as_str().unwrap_or("").to_string(),
            sc["block_reason"].clone(),
            sc["hint"].clone(),
        )
    };

    for kind in e2e_kinds {
        *scripted.lock().unwrap() = ScriptedErr {
            kind,
            msg: MSG_A,
            retryable: false,
        };
        let cli_a = run_cli_fetch(dir.path().to_path_buf()).await;
        let mcp_a = run_mcp_fetch(dir.path().to_path_buf()).await;

        *scripted.lock().unwrap() = ScriptedErr {
            kind,
            msg: MSG_B,
            retryable: false,
        };
        let cli_b = run_cli_fetch(dir.path().to_path_buf()).await;
        let mcp_b = run_mcp_fetch(dir.path().to_path_buf()).await;

        assert_eq!(
            cli_a, cli_b,
            "CLI exit_code/kind/block_reason/hint drifted on daemon message mutation for {kind:?}"
        );
        assert_eq!(
            mcp_a, mcp_b,
            "MCP kind/block_reason/hint drifted on daemon message mutation for {kind:?}"
        );
        assert_eq!(
            cli_a.1, mcp_a.0,
            "CLI and MCP JSON error kind should match for {kind:?}"
        );
    }

    server.abort();
}

async fn spawn_link_and_accept_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let mut lines = req.lines();
                let path = lines
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let mut accept_val = String::new();
                let mut referer_val = String::new();
                let mut sec_fetch_dest = String::new();
                let mut sec_fetch_mode = String::new();
                let mut sec_fetch_site = String::new();
                let mut sec_fetch_user = String::new();
                let mut upgrade_insecure = String::new();
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, val)) = line.split_once(':') {
                        let v = val.trim().to_string();
                        if name.eq_ignore_ascii_case("accept") {
                            accept_val = v;
                        } else if name.eq_ignore_ascii_case("referer") {
                            referer_val = v;
                        } else if name.eq_ignore_ascii_case("sec-fetch-dest") {
                            sec_fetch_dest = v;
                        } else if name.eq_ignore_ascii_case("sec-fetch-mode") {
                            sec_fetch_mode = v;
                        } else if name.eq_ignore_ascii_case("sec-fetch-site") {
                            sec_fetch_site = v;
                        } else if name.eq_ignore_ascii_case("sec-fetch-user") {
                            sec_fetch_user = v;
                        } else if name.eq_ignore_ascii_case("upgrade-insecure-requests") {
                            upgrade_insecure = v;
                        }
                    }
                }

                match path {
                    "/links" => {
                        let body = b"<html><body>ok</body></html>";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nLink: </docs/page.md>; rel=\"alternate\"; type=\"text/markdown\"\r\nlink: </feed.xml>; rel=\"alternate\"; type=\"application/atom+xml\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(hdr.as_bytes()).await;
                        let _ = socket.write_all(body).await;
                    }
                    "/echo-accept" => {
                        let body = format!(
                            "accept={accept_val}\nreferer={referer_val}\nsec-fetch-dest={sec_fetch_dest}\nsec-fetch-mode={sec_fetch_mode}\nsec-fetch-site={sec_fetch_site}\nsec-fetch-user={sec_fetch_user}\nupgrade-insecure-requests={upgrade_insecure}"
                        );
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(hdr.as_bytes()).await;
                        let _ = socket.write_all(body.as_bytes()).await;
                    }
                    _ => {
                        let _ = socket
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                }
            });
        }
    });

    format!("http://{}", addr)
}

#[tokio::test]
async fn transport_captures_multiple_link_headers_and_accept_markdown_direct_and_daemon() {
    use pleb::transport::{TransportClient, MARKDOWN_ACCEPT_HEADER};

    let base = spawn_link_and_accept_server().await;
    let expected_link = "</docs/page.md>; rel=\"alternate\"; type=\"text/markdown\", </feed.xml>; rel=\"alternate\"; type=\"application/atom+xml\"";

    // Direct (non-daemon) TransportClient
    let direct_dir = TempStateDir::new();
    let direct = TransportClient::new_direct(direct_dir.path(), None, Duration::from_secs(5))
        .expect("direct transport should initialize");

    let link_resp = direct.get(&format!("{base}/links")).await.unwrap();
    assert_eq!(link_resp.link_header.as_deref(), Some(expected_link));

    let default_accept = direct
        .get_with_options(
            &format!("{base}/echo-accept"),
            Duration::from_secs(5),
            64 * 1024,
            false,
        )
        .await
        .unwrap()
        .text();
    assert!(
        default_accept.contains("accept=text/html,application/xhtml+xml"),
        "expected Chrome default Accept header, got: {default_accept}"
    );
    assert!(default_accept.contains("sec-fetch-mode=navigate"));

    let md_accept = direct
        .get_with_options(
            &format!("{base}/echo-accept"),
            Duration::from_secs(5),
            64 * 1024,
            true,
        )
        .await
        .unwrap()
        .text();
    assert!(
        md_accept.contains(&format!("accept={MARKDOWN_ACCEPT_HEADER}")),
        "expected Markdown Accept header, got: {md_accept}"
    );
    assert!(md_accept.contains("sec-fetch-mode=navigate"));

    // Daemon-backed TransportClient over daemon.sock
    let daemon_dir = TempStateDir::new();
    let daemon_dir_clone = daemon_dir.path().to_path_buf();
    let handle =
        tokio::spawn(
            async move { run_daemon(daemon_dir_clone, Duration::from_secs(30), false).await },
        );
    let _ = wait_for_ping(daemon_dir.path()).await;

    let daemon_client = TransportClient::new_daemon(
        daemon_dir.path().to_path_buf(),
        None,
        Duration::from_secs(5),
        Duration::from_secs(30),
        false,
    );

    let daemon_link_resp = daemon_client.get(&format!("{base}/links")).await.unwrap();
    assert_eq!(daemon_link_resp.link_header.as_deref(), Some(expected_link));

    let daemon_default_accept = daemon_client
        .get_with_options(
            &format!("{base}/echo-accept"),
            Duration::from_secs(5),
            64 * 1024,
            false,
        )
        .await
        .unwrap()
        .text();
    assert!(
        daemon_default_accept.contains("accept=text/html,application/xhtml+xml"),
        "expected Chrome default Accept header over daemon.sock, got: {daemon_default_accept}"
    );
    assert!(daemon_default_accept.contains("sec-fetch-mode=navigate"));

    let daemon_md_accept = daemon_client
        .get_with_options(
            &format!("{base}/echo-accept"),
            Duration::from_secs(5),
            64 * 1024,
            true,
        )
        .await
        .unwrap()
        .text();
    assert!(
        daemon_md_accept.contains(&format!("accept={MARKDOWN_ACCEPT_HEADER}")),
        "expected Markdown Accept header over daemon.sock, got: {daemon_md_accept}"
    );
    assert!(daemon_md_accept.contains("sec-fetch-mode=navigate"));

    assert!(daemon_stop(daemon_dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn daemon_restarts_automatically_on_protocol_version_mismatch() {
    assert_eq!(PROTOCOL_VERSION, 7);
    let (base, _) = spawn_daemon_test_server().await;
    let dir = TempStateDir::new();
    let sock = socket_path(dir.path());

    let listener = UnixListener::bind(&sock).unwrap();
    let saw_shutdown = Arc::new(AtomicUsize::new(0));
    let saw_shutdown_c = Arc::clone(&saw_shutdown);
    let sock_c = sock.clone();

    let mock_task = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            if val["op"] == "shutdown" {
                saw_shutdown_c.fetch_add(1, Ordering::AcqRel);
                let mut hdr = DaemonResponseHeader::ok_empty();
                hdr.protocol_version = 1;
                hdr.build_id = BUILD_ID.to_string();
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
                drop(listener);
                let _ = std::fs::remove_file(&sock_c);
                break;
            } else {
                let mut hdr =
                    DaemonResponseHeader::version_mismatch("daemon protocol version mismatch");
                hdr.protocol_version = 1;
                hdr.build_id = BUILD_ID.to_string();
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
            }
        }
    });

    let resp = daemon_http_get_with_executable(
        dir.path(),
        None,
        Duration::from_secs(5),
        1024 * 1024,
        Duration::from_secs(5),
        false,
        &format!("{base}/fast-a"),
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap();

    assert_eq!(saw_shutdown.load(Ordering::Acquire), 1);
    assert_eq!(resp.text(), "alpha");
    let status = daemon_ping(dir.path())
        .await
        .expect("v5 daemon should be running");
    assert_eq!(status.protocol_version, PROTOCOL_VERSION);

    let _ = mock_task.await;
    let _ = daemon_stop(dir.path()).await;
}

#[tokio::test]
async fn adversarial_accept_markdown_no_sticky_leak_and_absent_link_is_none() {
    use pleb::transport::{TransportClient, MARKDOWN_ACCEPT_HEADER};

    let base = spawn_link_and_accept_server().await;

    // Direct client: accept_markdown=true followed by accept_markdown=false must restore Chrome Accept
    let direct_dir = TempStateDir::new();
    let direct = TransportClient::new_direct(direct_dir.path(), None, Duration::from_secs(5))
        .expect("direct transport should initialize");

    let first = direct
        .get_with_options(
            &format!("{base}/echo-accept"),
            Duration::from_secs(5),
            64 * 1024,
            true,
        )
        .await
        .unwrap();
    assert_eq!(first.link_header, None);
    assert!(first
        .text()
        .contains(&format!("accept={MARKDOWN_ACCEPT_HEADER}")));

    let second = direct
        .get_with_options(
            &format!("{base}/echo-accept"),
            Duration::from_secs(5),
            64 * 1024,
            false,
        )
        .await
        .unwrap();
    assert_eq!(second.link_header, None);
    let second_text = second.text();
    assert!(
        second_text.contains("accept=text/html,application/xhtml+xml")
            && !second_text.contains("text/markdown"),
        "accept_markdown leaked into subsequent direct request: {second_text}"
    );

    // Daemon client: same non-sticky invariant across pooled daemon.sock slot
    let daemon_dir = TempStateDir::new();
    let daemon_dir_clone = daemon_dir.path().to_path_buf();
    let handle =
        tokio::spawn(
            async move { run_daemon(daemon_dir_clone, Duration::from_secs(30), false).await },
        );
    let _ = wait_for_ping(daemon_dir.path()).await;

    let daemon_client = TransportClient::new_daemon(
        daemon_dir.path().to_path_buf(),
        None,
        Duration::from_secs(5),
        Duration::from_secs(30),
        false,
    );
    let d1 = daemon_client
        .get_with_options(
            &format!("{base}/echo-accept"),
            Duration::from_secs(5),
            64 * 1024,
            true,
        )
        .await
        .unwrap();
    assert_eq!(d1.link_header, None);
    assert!(d1
        .text()
        .contains(&format!("accept={MARKDOWN_ACCEPT_HEADER}")));

    let d2 = daemon_client
        .get_with_options(
            &format!("{base}/echo-accept"),
            Duration::from_secs(5),
            64 * 1024,
            false,
        )
        .await
        .unwrap();
    assert_eq!(d2.link_header, None);
    let d2_text = d2.text();
    assert!(
        d2_text.contains("accept=text/html,application/xhtml+xml")
            && !d2_text.contains("text/markdown"),
        "accept_markdown leaked into subsequent daemon request: {d2_text}"
    );

    assert!(daemon_stop(daemon_dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn transport_subresource_headers_and_referer_direct_and_daemon() {
    use pleb::transport::{
        RequestHeaderOptions, SubresourceDest, TransportClient, ASSET_ACCEPT_HEADER,
        IMAGE_ACCEPT_HEADER,
    };

    assert_eq!(PROTOCOL_VERSION, 7);
    let base = spawn_link_and_accept_server().await;
    let echo_url = format!("{base}/echo-accept");

    async fn assert_client_subresource_headers(client: &TransportClient, base: &str, url: &str) {
        // 1. SubresourceDest::Image with same-origin Referer
        let same_origin_ref = format!("{base}/docs/page");
        let img_same = client
            .get_with_request_options(
                url,
                Duration::from_secs(5),
                64 * 1024,
                &RequestHeaderOptions {
                    accept_markdown: false,
                    referer: Some(same_origin_ref.clone()),
                    subresource_dest: Some(SubresourceDest::Image),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .text();
        assert!(
            img_same.contains(&format!("accept={IMAGE_ACCEPT_HEADER}")),
            "expected image Accept, got: {img_same}"
        );
        assert!(img_same.contains(&format!("referer={same_origin_ref}")));
        assert!(img_same.contains("sec-fetch-dest=image"));
        assert!(img_same.contains("sec-fetch-mode=no-cors"));
        assert!(img_same.contains("sec-fetch-site=same-origin"));
        assert!(
            img_same.contains("sec-fetch-user=\n"),
            "Sec-Fetch-User must be omitted on subresources: {img_same}"
        );
        assert!(
            img_same.ends_with("upgrade-insecure-requests="),
            "Upgrade-Insecure-Requests must be omitted on subresources: {img_same}"
        );

        // 2. SubresourceDest::Image with cross-site Referer
        let cross_site_ref = "https://docs.example.com/".to_string();
        let img_cross = client
            .get_with_request_options(
                url,
                Duration::from_secs(5),
                64 * 1024,
                &RequestHeaderOptions {
                    accept_markdown: false,
                    referer: Some(cross_site_ref.clone()),
                    subresource_dest: Some(SubresourceDest::Image),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .text();
        assert!(img_cross.contains(&format!("referer={cross_site_ref}")));
        assert!(img_cross.contains("sec-fetch-dest=image"));
        assert!(img_cross.contains("sec-fetch-mode=no-cors"));
        assert!(img_cross.contains("sec-fetch-site=cross-site"));
        assert!(img_cross.contains("sec-fetch-user=\n"));
        assert!(img_cross.ends_with("upgrade-insecure-requests="));

        // 3. SubresourceDest::Asset with no Referer
        let asset_none = client
            .get_with_request_options(
                url,
                Duration::from_secs(5),
                64 * 1024,
                &RequestHeaderOptions {
                    accept_markdown: false,
                    referer: None,
                    subresource_dest: Some(SubresourceDest::Asset),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .text();
        assert!(
            asset_none.contains(&format!("accept={ASSET_ACCEPT_HEADER}")),
            "expected asset Accept, got: {asset_none}"
        );
        assert!(asset_none.contains("referer=\n"));
        assert!(asset_none.contains("sec-fetch-dest=empty"));
        assert!(asset_none.contains("sec-fetch-mode=no-cors"));
        assert!(asset_none.contains("sec-fetch-site=none"));
        assert!(asset_none.contains("sec-fetch-user=\n"));
        assert!(asset_none.ends_with("upgrade-insecure-requests="));

        // 4. Subsequent navigation request restores Chrome navigation headers with zero leakage
        let nav_after = client
            .get_with_request_options(
                url,
                Duration::from_secs(5),
                64 * 1024,
                &RequestHeaderOptions::default(),
            )
            .await
            .unwrap()
            .text();
        assert!(nav_after.contains("accept=text/html,application/xhtml+xml"));
        assert!(nav_after.contains("referer=\n"));
        assert!(nav_after.contains("sec-fetch-dest=document"));
        assert!(nav_after.contains("sec-fetch-mode=navigate"));
        assert!(nav_after.contains("sec-fetch-site=none"));
        assert!(nav_after.contains("sec-fetch-user=?1"));
        assert!(nav_after.ends_with("upgrade-insecure-requests=1"));
    }

    // Direct (non-daemon) TransportClient
    let direct_dir = TempStateDir::new();
    let direct = TransportClient::new_direct(direct_dir.path(), None, Duration::from_secs(5))
        .expect("direct transport should initialize");
    assert_client_subresource_headers(&direct, &base, &echo_url).await;

    // Daemon-backed TransportClient over daemon.sock (PROTOCOL_VERSION == 5)
    let daemon_dir = TempStateDir::new();
    let daemon_dir_clone = daemon_dir.path().to_path_buf();
    let handle =
        tokio::spawn(
            async move { run_daemon(daemon_dir_clone, Duration::from_secs(30), false).await },
        );
    let _ = wait_for_ping(daemon_dir.path()).await;

    let daemon_client = TransportClient::new_daemon(
        daemon_dir.path().to_path_buf(),
        None,
        Duration::from_secs(5),
        Duration::from_secs(30),
        false,
    );
    assert_client_subresource_headers(&daemon_client, &base, &echo_url).await;

    assert!(daemon_stop(daemon_dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn adversarial_subresource_ssrf_referer_and_image_accept_precedence() {
    use pleb::policy::source::{compute_safe_referer, is_safe_subresource_url};
    use pleb::transport::{
        RequestHeaderOptions, SubresourceDest, TransportClient, IMAGE_ACCEPT_HEADER,
    };
    use url::Url;

    let public_parent =
        Url::parse("https://alice:s3cr3t@docs.example.com/priv?tok=9#frag").unwrap();

    // CGNAT (100.64.0.0/10), IMDS (169.254.169.254), IPv4-mapped IPv6 IMDS, unspecified/broadcast
    for blocked in [
        "https://100.64.0.1/cgnat.png",
        "https://100.127.255.254/cgnat-high.png",
        "https://169.254.169.254/latest/meta-data",
        "https://[::ffff:169.254.169.254]/latest/meta-data",
        "https://0.0.0.0/unspecified.png",
        "https://255.255.255.255/broadcast.png",
        "http://cdn.example.com/downgrade.png",
    ] {
        let tgt = Url::parse(blocked).unwrap();
        assert!(
            !is_safe_subresource_url(&public_parent, &tgt),
            "SSRF/downgrade target must be blocked: {blocked}"
        );
    }

    // Boundary public IPs immediately outside CGNAT 100.64.0.0/10 remain allowed
    for allowed in [
        "https://100.63.255.255/below-cgnat.png",
        "https://100.128.0.0/above-cgnat.png",
        "https://cdn.example.net/diagram.webp",
    ] {
        let tgt = Url::parse(allowed).unwrap();
        assert!(
            is_safe_subresource_url(&public_parent, &tgt),
            "public target should be allowed: {allowed}"
        );
    }

    // Loopback HTTPS -> HTTP downgrade must be rejected even on identical host+port
    let local_https = Url::parse("https://127.0.0.1:8443/page").unwrap();
    assert!(!is_safe_subresource_url(
        &local_https,
        &Url::parse("http://127.0.0.1:8443/img.png").unwrap()
    ));

    // Referer policy: zero HTTPS->HTTP leak, userinfo/fragment stripped same-origin, origin-only cross-origin
    assert_eq!(
        compute_safe_referer(
            &public_parent,
            &Url::parse("http://docs.example.com/a.png").unwrap()
        ),
        None
    );
    assert_eq!(
        compute_safe_referer(
            &public_parent,
            &Url::parse("https://docs.example.com/a.png").unwrap()
        )
        .as_deref(),
        Some("https://docs.example.com/priv?tok=9")
    );
    assert_eq!(
        compute_safe_referer(
            &public_parent,
            &Url::parse("https://cdn.example.net/a.png").unwrap()
        )
        .as_deref(),
        Some("https://docs.example.com/")
    );

    // SubresourceDest::Image must take precedence over accept_markdown=true (no text/markdown leak)
    let base = spawn_link_and_accept_server().await;
    let direct_dir = TempStateDir::new();
    let direct = TransportClient::new_direct(direct_dir.path(), None, Duration::from_secs(5))
        .expect("direct transport should initialize");
    let body = direct
        .get_with_request_options(
            &format!("{base}/echo-accept"),
            Duration::from_secs(5),
            64 * 1024,
            &RequestHeaderOptions {
                accept_markdown: true,
                referer: Some("https://docs.example.com/".to_string()),
                subresource_dest: Some(SubresourceDest::Image),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .text();
    assert!(
        body.contains(&format!("accept={IMAGE_ACCEPT_HEADER}")) && !body.contains("text/markdown"),
        "SubresourceDest::Image must not leak markdown Accept header: {body}"
    );
}

#[tokio::test]
async fn daemon_rejects_version_mismatch_before_executing_upstream_http_request() {
    use pleb::daemon::protocol::read_frame;
    use tokio::net::UnixStream;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                hits.fetch_add(1, Ordering::AcqRel);
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });

    let dir = TempStateDir::new();
    let dir_clone = dir.path().to_path_buf();
    let handle =
        tokio::spawn(async move { run_daemon(dir_clone, Duration::from_secs(30), false).await });
    let _ = wait_for_ping(dir.path()).await;

    let stream = UnixStream::connect(socket_path(dir.path())).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let req = serde_json::json!({
        "op": "http_get",
        "url": format!("http://{addr}/must-not-hit"),
        "proxy": null,
        "timeout_ms": 5000,
        "max_body_bytes": 65536,
        "expected_protocol_version": PROTOCOL_VERSION,
        "expected_build_id": "stale-client-build",
    });
    let mut line = serde_json::to_string(&req).unwrap();
    line.push('\n');
    write_half.write_all(line.as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();

    let mut reader = BufReader::new(read_half);
    let (hdr, body) = read_frame(&mut reader).await.unwrap();
    assert!(!hdr.ok);
    assert_eq!(hdr.build_id, BUILD_ID);
    assert_eq!(hdr.protocol_version, PROTOCOL_VERSION);
    assert_eq!(
        hdr.error_kind,
        Some(pleb::transport::TransportErrorKind::ProtocolMismatch)
    );
    assert!(body.is_empty());
    assert_eq!(
        hits.load(Ordering::Acquire),
        0,
        "daemon must reject mismatched build_id before hitting upstream origin"
    );

    assert!(daemon_stop(dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn daemon_cancels_inflight_cef_render_on_client_disconnect() {
    use pleb::daemon::daemon_cef_render;
    use pleb::transport::cef::CefRenderOptions;

    let dir = TempStateDir::new();
    let cef_dir = dir.path().join("cef");
    std::fs::create_dir_all(&cef_dir).unwrap();
    let renderer_bin = cef_dir.join("pleb-renderer");
    let started_flag = dir.path().join("slow-started.flag");

    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v1
import json, sys, time

flag_path = {flag_path:?}
sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v1", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    req = json.loads(line)
    url = req["url"]
    if url.endswith("/slow"):
        with open(flag_path, "w") as f:
            f.write("started\n")
        time.sleep(6.0)
        html = b"<html><body>slow</body></html>"
    else:
        html = b"<html><body>fast-ok</body></html>"
    hdr = {{"status_code": 200, "final_url": url, "html_bytes": len(html), "error": None}}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.flush()
"#,
        flag_path = started_flag,
        platform = pleb::transport::cef::expected_platform_sandbox()
    );
    std::fs::write(&renderer_bin, script).unwrap();
    std::fs::set_permissions(&renderer_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dir_clone = dir.path().to_path_buf();
    let handle =
        tokio::spawn(async move { run_daemon(dir_clone, Duration::from_secs(30), false).await });
    let _ = wait_for_ping(dir.path()).await;

    // Launch slow CEF render and wait until the renderer child has received it.
    let slow_dir = dir.path().to_path_buf();
    let slow_task = tokio::spawn(async move {
        daemon_cef_render(
            &slow_dir,
            None,
            Duration::from_secs(10),
            Duration::from_secs(30),
            false,
            "https://mock.example/slow",
            &pleb::transport::cef::CefRenderOptions::default(),
        )
        .await
    });

    for _ in 0..200 {
        if started_flag.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        started_flag.exists(),
        "slow mock CEF renderer should have started"
    );

    // Abort client -> closes daemon.sock stream -> daemon cancels in-flight CEF render & frees slot.
    slow_task.abort();
    let _ = slow_task.await;

    let mut settled = false;
    for _ in 0..40 {
        if let Some(st) = daemon_ping(dir.path()).await {
            if st.active_requests == 0 {
                settled = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        settled,
        "active_requests must drop to 0 promptly after CEF client disconnect"
    );

    // Follow-up fast CEF render completes quickly instead of waiting for the 6s cancelled render.
    let fast_start = Instant::now();
    let fast = daemon_cef_render(
        dir.path(),
        None,
        Duration::from_secs(5),
        Duration::from_secs(30),
        false,
        "https://mock.example/fast",
        &CefRenderOptions::default(),
    )
    .await
    .unwrap();
    assert!(fast.html.contains("fast-ok"));
    assert!(
        fast_start.elapsed() < Duration::from_secs(2),
        "follow-up CEF render took {:?}, suggesting cancelled render held slot lock",
        fast_start.elapsed()
    );

    assert!(daemon_stop(dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn daemon_v4_round_trips_web_bot_auth_and_disable_redirects() {
    use pleb::transport::{RequestHeaderOptions, TransportClient, WebBotAuthHeaders};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_sig = Arc::new(std::sync::Mutex::new(None::<String>));
    let seen_sig_srv = Arc::clone(&seen_sig);
    let follow_hits = Arc::new(AtomicUsize::new(0));
    let follow_hits_srv = Arc::clone(&follow_hits);

    let srv = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let seen_sig = Arc::clone(&seen_sig_srv);
            let follow_hits = Arc::clone(&follow_hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let mut lines = raw.lines();
                let path = lines
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("signature") {
                            *seen_sig.lock().unwrap() = Some(v.trim().to_string());
                        }
                    }
                }
                let resp = match path {
                    "/302" => "HTTP/1.1 302 Found\r\nLocation: /target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "/target" => {
                        follow_hits.fetch_add(1, Ordering::SeqCst);
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let dir = TempStateDir::new();
    let dir_clone = dir.path().to_path_buf();
    let handle =
        tokio::spawn(async move { run_daemon(dir_clone, Duration::from_secs(30), false).await });
    let status = wait_for_ping(dir.path()).await;
    assert_eq!(status.protocol_version, 7);

    let client = TransportClient::new_daemon(
        dir.path().to_path_buf(),
        None,
        Duration::from_secs(5),
        Duration::from_secs(30),
        false,
    );
    let resp = client
        .get_with_request_options(
            &format!("http://{addr}/302"),
            Duration::from_secs(5),
            64 * 1024,
            &RequestHeaderOptions {
                disable_redirects: true,
                web_bot_auth: Some(WebBotAuthHeaders {
                    signature: "sig1=:dGVzdA==:".to_string(),
                    signature_input: "sig1=(\"@authority\" \"signature-agent\");created=1"
                        .to_string(),
                    signature_agent: "\"https://agent.example.com\"".to_string(),
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(resp.status, 302);
    assert!(resp
        .location_header
        .as_deref()
        .is_some_and(|l| l.ends_with("/target")));
    assert_eq!(seen_sig.lock().unwrap().as_deref(), Some("sig1=:dGVzdA==:"));
    assert_eq!(follow_hits.load(Ordering::SeqCst), 0);

    srv.abort();
    assert!(daemon_stop(dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn daemon_cef_render_roundtrips_reveal_and_capture_metadata() {
    use pleb::daemon::daemon_cef_render;
    use pleb::extract::RevealPolicy;
    use pleb::transport::cef::CefRenderOptions;
    use std::os::unix::fs::PermissionsExt;

    let dir = TempStateDir::new();
    let cef_dir = dir.path().join("cef");
    std::fs::create_dir_all(&cef_dir).unwrap();
    let renderer_bin = cef_dir.join("pleb-renderer");

    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v1
import json, sys

sys.stdout.write(json.dumps({{"ready": True, "protocol": "v6-meta", "sandbox_capability": "sandbox-v1", "policy_revision": "egress-v1", "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}}, "error": None, "error_kind": None}}) + "\n")
sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    req = json.loads(line)
    assert req["reveal"] == "tabs", req
    assert req["scroll"] == 3, req
    html = b"<html><body><main><p>Base body</p></main></body></html>"
    meta = json.dumps({{
        "revealed_panels": [{{
            "kind": "tab",
            "label": "Go",
            "section_heading": "SDK",
            "heading_level": 3,
            "html": "<div><p>go get sdk</p></div>"
        }}],
        "datasets": [{{
            "url": "https://example.com/api/items.json",
            "mime_type": "application/json",
            "byte_count": 512
        }}],
        "reveal_capped": True,
        "scroll_steps_performed": 3,
        "reveal_warning": "partial reveal"
    }}).encode("utf-8")
    hdr = {{
        "status_code": 200,
        "final_url": req["url"],
        "html_bytes": len(html),
        "meta_bytes": len(meta),
        "error": None
    }}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.write(meta)
    sys.stdout.buffer.flush()
"#,
        platform = pleb::transport::cef::expected_platform_sandbox()
    );
    std::fs::write(&renderer_bin, script).unwrap();
    std::fs::set_permissions(&renderer_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dir_clone = dir.path().to_path_buf();
    let handle =
        tokio::spawn(async move { run_daemon(dir_clone, Duration::from_secs(30), false).await });
    let status = wait_for_ping(dir.path()).await;
    assert_eq!(status.protocol_version, 7);

    let res = daemon_cef_render(
        dir.path(),
        None,
        Duration::from_secs(10),
        Duration::from_secs(30),
        false,
        "https://example.com/docs",
        &CefRenderOptions {
            wait_for_selector: None,
            reveal: RevealPolicy::Tabs,
            scroll_steps: 3,
        },
    )
    .await
    .unwrap();
    assert_eq!(res.status_code, 200);
    assert!(res.html.contains("Base body"));
    assert_eq!(res.capture_meta.revealed_panels.len(), 1);
    assert_eq!(res.capture_meta.revealed_panels[0].label, "Go");
    assert_eq!(res.capture_meta.datasets.len(), 1);
    assert_eq!(
        res.capture_meta.datasets[0].url,
        "https://example.com/api/items.json"
    );
    assert!(res.capture_meta.reveal_capped);
    assert_eq!(res.capture_meta.scroll_steps_performed, 3);
    assert_eq!(
        res.capture_meta.reveal_warning.as_deref(),
        Some("partial reveal")
    );

    assert!(daemon_stop(dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn daemon_refuses_symlinked_lock_socket_and_log_paths() {
    use std::os::unix::fs::{symlink, MetadataExt};

    // 1. Symlinked daemon.lock is refused before binding.
    let lock_dir = TempStateDir::new();
    let target = lock_dir.path().join("outside.txt");
    std::fs::write(&target, b"keep").unwrap();
    symlink(&target, lock_dir.path().join("daemon.lock")).unwrap();
    let err = run_daemon(lock_dir.path().to_path_buf(), Duration::from_secs(5), false)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("daemon lock file"),
        "unexpected lock error: {err:#}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");

    // 2. Symlinked daemon.sock is refused by both server startup and client connection.
    let sock_dir = TempStateDir::new();
    let decoy = sock_dir.path().join("decoy.txt");
    std::fs::write(&decoy, b"untouched").unwrap();
    symlink(&decoy, sock_dir.path().join("daemon.sock")).unwrap();
    let err = run_daemon(sock_dir.path().to_path_buf(), Duration::from_secs(5), false)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("non-socket daemon path"),
        "unexpected socket error: {err:#}"
    );
    assert_eq!(std::fs::read(&decoy).unwrap(), b"untouched");
    assert!(daemon_ping(sock_dir.path()).await.is_none());

    // 3. Symlinked daemon.log is refused by detached daemon auto-spawn.
    let log_dir = TempStateDir::new();
    let log_target = log_dir.path().join("protected.log");
    std::fs::write(&log_target, b"sealed").unwrap();
    symlink(&log_target, log_dir.path().join("daemon.log")).unwrap();
    let client = pleb::transport::TransportClient::new_daemon(
        log_dir.path().to_path_buf(),
        None,
        Duration::from_secs(2),
        Duration::from_secs(5),
        false,
    )
    .with_daemon_executable(Some(std::path::PathBuf::from(env!("CARGO_BIN_EXE_pleb"))));
    let err = client.get("http://127.0.0.1:1/").await.unwrap_err();
    assert!(
        err.to_string().contains("daemon.log") || err.to_string().contains("daemon"),
        "unexpected daemon.log error: {err:#}"
    );
    assert_eq!(std::fs::read(&log_target).unwrap(), b"sealed");

    // 4. Normal daemon binds daemon.sock with 0o600 permissions and passes mutual peer_cred.
    let ok_dir = TempStateDir::new();
    let state_dir = ok_dir.path().to_path_buf();
    let handle = tokio::spawn(async move {
        let _ = run_daemon(state_dir, Duration::from_secs(10), false).await;
    });
    let mut ready = false;
    for _ in 0..80 {
        if daemon_ping(ok_dir.path()).await.is_some() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ready, "daemon failed to come up");
    let sock_meta = std::fs::symlink_metadata(ok_dir.path().join("daemon.sock")).unwrap();
    assert_eq!(sock_meta.mode() & 0o777, 0o600);
    assert!(daemon_stop(ok_dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn daemon_enforces_concurrent_connection_cap_and_rotates_oversized_log() {
    use std::os::unix::fs::symlink;
    use tokio::net::UnixStream;

    // 1. Concurrent connection cap: saturate all 64 slots and verify the 65th fails fast
    // with a bounded error frame instead of hanging or exhausting file descriptors.
    let cap_dir = TempStateDir::new();
    let state_dir = cap_dir.path().to_path_buf();
    let handle = tokio::spawn(async move {
        let _ = run_daemon(state_dir, Duration::from_secs(30), false).await;
    });
    wait_for_ping(cap_dir.path()).await;

    let sock = socket_path(cap_dir.path());
    let mut held_streams = Vec::with_capacity(64);
    for _ in 0..64 {
        held_streams.push(UnixStream::connect(&sock).await.unwrap());
    }
    // Give the accept loop a moment to admit all 64 connections into the semaphore.
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut overflow = UnixStream::connect(&sock).await.unwrap();
    let mut line = String::new();
    let read_n = tokio::time::timeout(
        Duration::from_secs(2),
        BufReader::new(&mut overflow).read_line(&mut line),
    )
    .await
    .expect("65th connection must fail immediately rather than hanging")
    .unwrap();
    assert!(
        read_n > 0,
        "expected bounded error header frame on overflow"
    );
    let hdr: DaemonResponseHeader = serde_json::from_str(line.trim()).unwrap();
    assert!(!hdr.ok);
    assert!(
        hdr.error
            .as_deref()
            .is_some_and(|m| m.contains("connection limit")),
        "unexpected overflow error header: {hdr:?}"
    );

    // Releasing held connections restores normal daemon responsiveness.
    drop(held_streams);
    let mut recovered = false;
    for _ in 0..40 {
        if daemon_ping(cap_dir.path()).await.is_some() {
            recovered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(recovered, "daemon should recover after held sockets close");
    assert!(daemon_stop(cap_dir.path()).await.unwrap());
    let _ = handle.await;

    // 2. Oversized daemon.log (> 4 MiB) rotates to daemon.log.1 on detached auto-spawn.
    let (base, _slow) = spawn_daemon_test_server().await;
    let rot_dir = TempStateDir::new();
    let log_file = rot_dir.path().join("daemon.log");
    let oversized = vec![b'x'; 4 * 1024 * 1024 + 128];
    std::fs::write(&log_file, &oversized).unwrap();

    let resp = daemon_http_get_with_executable(
        rot_dir.path(),
        None,
        Duration::from_secs(5),
        1024,
        Duration::from_secs(30),
        false,
        &format!("{base}/fast-a"),
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap();
    assert_eq!(resp.text(), "alpha");

    let rotated = rot_dir.path().join("daemon.log.1");
    assert!(
        rotated.exists(),
        "oversized daemon.log must rotate to daemon.log.1"
    );
    assert_eq!(
        std::fs::metadata(&rotated).unwrap().len(),
        oversized.len() as u64
    );
    assert!(
        std::fs::metadata(&log_file).unwrap().len() < oversized.len() as u64,
        "fresh daemon.log should be smaller than the rotated file"
    );
    assert!(daemon_stop(rot_dir.path()).await.unwrap());

    // 3. Symlinked daemon.log.1 backup is refused before rotating oversized daemon.log.
    let sym_dir = TempStateDir::new();
    let protected = sym_dir.path().join("protected-backup.txt");
    std::fs::write(&protected, b"do-not-overwrite").unwrap();
    std::fs::write(sym_dir.path().join("daemon.log"), &oversized).unwrap();
    symlink(&protected, sym_dir.path().join("daemon.log.1")).unwrap();
    let err = daemon_http_get_with_executable(
        sym_dir.path(),
        None,
        Duration::from_secs(5),
        1024,
        Duration::from_secs(30),
        false,
        &format!("{base}/fast-a"),
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("daemon log backup") || err.to_string().contains("daemon"),
        "unexpected symlink backup error: {err:#}"
    );
    assert_eq!(std::fs::read(&protected).unwrap(), b"do-not-overwrite");
}

#[tokio::test]
async fn daemon_in_memory_digest_buffer_replays_pinned_reads_without_disk_writes_and_enforces_custody(
) {
    use pleb::arguments::Sha256Digest;
    use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
    use pleb::context::{RuntimeConfig, RuntimeContext};
    use pleb::extract::ExtractOptions;
    use pleb::fetch::{fetch_document, FetchError, FetchOptions};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let count_page_cache_files = |dir: &Path| -> usize {
        let pc = dir.join("page-cache");
        let Ok(rd) = std::fs::read_dir(&pc) else {
            return 0;
        };
        rd.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .count()
    };

    let wiki_hits = Arc::new(AtomicUsize::new(0));
    let nostore_hits = Arc::new(AtomicUsize::new(0));
    let wiki_hits_srv = Arc::clone(&wiki_hits);
    let nostore_hits_srv = Arc::clone(&nostore_hits);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let wiki_html = "<html><head><title>Wiki Doc</title></head><body><main><h1>Wiki Doc</h1><h2>Overview</h2><p>Intro text.</p><h2>Details</h2><p>Unique section two detail payload.</p></main></body></html>";
        let nostore_html = "<html><head><title>Secret Doc</title></head><body><main><h1>Secret Doc</h1><h2>Section A</h2><p>Ephemeral body.</p><h2>Section B</h2><p>Never store this.</p></main></body></html>";
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let wiki_hits_c = Arc::clone(&wiki_hits_srv);
            let nostore_hits_c = Arc::clone(&nostore_hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = match path {
                    "/wiki" => {
                        wiki_hits_c.fetch_add(1, Ordering::SeqCst);
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: private, max-age=60\r\nVary: Cookie\r\nSet-Cookie: sid=ephemeral; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            wiki_html.len(),
                            wiki_html
                        )
                    }
                    "/nostore" => {
                        nostore_hits_c.fetch_add(1, Ordering::SeqCst);
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: private, no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            nostore_html.len(),
                            nostore_html
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let state = TempStateDir::new();
    let ctx = RuntimeContext::new(RuntimeConfig {
        state_dir: state.path().to_path_buf(),
        timeout: Duration::from_secs(5),
        cef_timeout: Duration::from_secs(5),
        daemon_idle_timeout: Duration::from_secs(30),
        use_daemon: true,
        no_web_bot_auth: true,
        allow_local_page_cache_for_tests: true,
        daemon_executable: Some(std::path::PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
        cef_renderer_executable: Some(state.path().join("missing-cef")),
        ..Default::default()
    })
    .unwrap();

    let wiki_url = format!("http://localhost:{}/wiki", addr.port());
    let nostore_url = format!("http://localhost:{}/nostore", addr.port());

    // 1. Outline fetch hits origin once; page-cache rejects Vary:Cookie/Set-Cookie/private (zero disk writes).
    let outline_opts = FetchOptions {
        extract: ExtractOptions {
            outline: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let outline = fetch_document(&ctx, &wiki_url, &outline_opts)
        .await
        .unwrap();
    assert_eq!(wiki_hits.load(Ordering::SeqCst), 1);
    assert!(!outline.cached);
    let digest = outline.acquired_sha256.clone();
    let digest_pin: Sha256Digest = digest.parse().unwrap();
    assert_eq!(count_page_cache_files(state.path()), 0);

    // 2. Pinned section read with --expect-sha256 replays from daemon RAM with zero origin hits.
    let pinned_section_opts = FetchOptions {
        expected_sha256: Some(digest_pin),
        extract: ExtractOptions {
            sections: vec!["#3".to_string()],
            ..Default::default()
        },
        ..Default::default()
    };
    let section = fetch_document(&ctx, &wiki_url, &pinned_section_opts)
        .await
        .unwrap();
    assert_eq!(
        wiki_hits.load(Ordering::SeqCst),
        1,
        "pinned digest read must hit in-memory daemon buffer without re-acquiring"
    );
    assert!(section.cached);
    assert_eq!(section.acquired_sha256, digest);
    assert!(
        section
            .content
            .contains("Unique section two detail payload."),
        "section content={}",
        section.content
    );
    assert_eq!(count_page_cache_files(state.path()), 0);

    // 3. Bare URL lookup without expected_sha256 MUST NOT hit the digest buffer.
    let unpinned_opts = FetchOptions {
        extract: ExtractOptions {
            sections: vec!["#3".to_string()],
            ..Default::default()
        },
        ..Default::default()
    };
    let unpinned = fetch_document(&ctx, &wiki_url, &unpinned_opts)
        .await
        .unwrap();
    assert_eq!(
        wiki_hits.load(Ordering::SeqCst),
        2,
        "bare URL fetch must never replay from digest buffer"
    );
    assert!(!unpinned.cached);

    // 4. --no-cache MUST bypass the digest buffer even with matching expected_sha256.
    let mut no_cache_opts = pinned_section_opts.clone();
    no_cache_opts.no_cache = true;
    let fresh = fetch_document(&ctx, &wiki_url, &no_cache_opts)
        .await
        .unwrap();
    assert_eq!(
        wiki_hits.load(Ordering::SeqCst),
        3,
        "--no-cache must bypass daemon digest buffer"
    );
    assert!(!fresh.cached);

    // 5. Wrong expected_sha256 misses the digest buffer and surfaces DigestMismatch.
    let wrong_pin = FetchOptions {
        expected_sha256: Some("0".repeat(64).parse::<Sha256Digest>().unwrap()),
        ..Default::default()
    };
    let mismatch = fetch_document(&ctx, &wiki_url, &wrong_pin)
        .await
        .unwrap_err();
    assert!(
        matches!(mismatch, FetchError::DigestMismatch { .. }),
        "expected DigestMismatch, got {mismatch:?}"
    );
    assert_eq!(wiki_hits.load(Ordering::SeqCst), 4);

    // 6. Cache-Control: no-store MUST NEVER be stored or replayed, even with expected_sha256.
    let ns_outline = fetch_document(&ctx, &nostore_url, &outline_opts)
        .await
        .unwrap();
    assert_eq!(nostore_hits.load(Ordering::SeqCst), 1);
    let ns_pinned = FetchOptions {
        expected_sha256: Some(ns_outline.acquired_sha256.parse::<Sha256Digest>().unwrap()),
        extract: ExtractOptions {
            sections: vec!["#3".to_string()],
            ..Default::default()
        },
        ..Default::default()
    };
    let ns_second = fetch_document(&ctx, &nostore_url, &ns_pinned)
        .await
        .unwrap();
    assert_eq!(
        nostore_hits.load(Ordering::SeqCst),
        2,
        "Cache-Control: no-store must never be stored in daemon digest buffer"
    );
    assert!(!ns_second.cached);

    // 7. Authenticated requests MUST NEVER store or replay from the daemon digest buffer.
    let pin = CookieDomainPin::parse("localhost").unwrap();
    let jar = PinnedCookieJar::from_cookie_header_reader(b"session=secret-token".as_slice(), pin)
        .unwrap();
    let auth_ctx = RuntimeContext::new_authenticated(
        RuntimeConfig {
            state_dir: state.path().to_path_buf(),
            timeout: Duration::from_secs(5),
            cef_timeout: Duration::from_secs(5),
            daemon_idle_timeout: Duration::from_secs(30),
            use_daemon: true,
            no_web_bot_auth: true,
            daemon_executable: Some(std::path::PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
            cef_renderer_executable: Some(state.path().join("missing-cef")),
            ..Default::default()
        },
        jar,
        None,
    )
    .unwrap();
    let auth_first = fetch_document(&auth_ctx, &wiki_url, &pinned_section_opts)
        .await
        .unwrap();
    assert_eq!(
        wiki_hits.load(Ordering::SeqCst),
        5,
        "authenticated fetch must never read from anonymous daemon digest buffer"
    );
    assert!(!auth_first.cached);

    // Stop daemon and verify no page-cache files were ever written on disk.
    assert!(daemon_stop(state.path()).await.unwrap());
    assert_eq!(count_page_cache_files(state.path()), 0);
}

#[tokio::test]
async fn detached_daemon_writes_timestamped_ready_and_stopped_lifecycle_lines_and_cache_tags() {
    let (base, _slow) = spawn_daemon_test_server().await;
    let dir = TempStateDir::new();

    let resp = daemon_http_get_with_executable(
        dir.path(),
        None,
        Duration::from_secs(5),
        1024 * 1024,
        Duration::from_secs(30),
        false,
        &format!("{base}/fast-a"),
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap();
    assert_eq!(resp.text(), "alpha");

    assert!(daemon_stop(dir.path()).await.unwrap());

    let log_text = std::fs::read_to_string(dir.path().join("daemon.log")).unwrap();
    let ready_line = log_text
        .lines()
        .find(|l| l.contains("INFO pleb::daemon::server: daemon ready "))
        .unwrap_or_else(|| panic!("expected daemon ready line in daemon.log, got:\n{log_text}"));
    assert!(
        ready_line.len() > 25
            && ready_line.as_bytes()[4] == b'-'
            && ready_line.as_bytes()[10] == b'T'
            && ready_line.as_bytes()[23] == b'Z',
        "expected UTC ISO-8601 timestamp prefix on ready line: {ready_line}"
    );
    assert!(
        ready_line.contains(&format!("build_id={}", pleb::daemon::BUILD_ID))
            && ready_line.contains(&format!("protocol={}", pleb::daemon::PROTOCOL_VERSION)),
        "ready line missing identity fields: {ready_line}"
    );

    let stopped_line = log_text
        .lines()
        .find(|l| l.contains("INFO pleb::daemon::server: daemon stopped "))
        .unwrap_or_else(|| panic!("expected daemon stopped line in daemon.log, got:\n{log_text}"));
    assert!(
        stopped_line.contains("reason=rpc_shutdown")
            && stopped_line.contains("drain=clean")
            && stopped_line.contains("requests_served=1"),
        "stopped line missing expected fields: {stopped_line}"
    );

    for cache_sub in ["data", "cef-cache"] {
        let tag = std::fs::read_to_string(dir.path().join(cache_sub).join("CACHEDIR.TAG"))
            .unwrap_or_else(|e| panic!("missing CACHEDIR.TAG in {cache_sub}: {e}"));
        assert!(
            tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n"),
            "unexpected CACHEDIR.TAG content in {cache_sub}: {tag}"
        );
    }
}

#[tokio::test]
async fn stale_mcp_client_never_stops_upgraded_daemon_and_reuses_compatible_protocol() {
    use std::io::{BufRead as _, Write as _};
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    let dir = TempStateDir::new();
    let bin_dir = TempStateDir::new();
    let live_bin = bin_dir.path().join("pleb-live");
    std::fs::copy(env!("CARGO_BIN_EXE_pleb"), &live_bin).unwrap();
    std::fs::set_permissions(&live_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Launch a real long-lived `pleb mcp` process from `live_bin` so it records its startup inode.
    let mut child = Command::new(&live_bin)
        .arg("--state-dir")
        .arg(dir.path())
        .arg("mcp")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_DAEMON_EXECUTABLE")
        .env_remove("PLEB_NO_DAEMON")
        .env_remove("PLEB_PROXY")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut stdout_reader = std::io::BufReader::new(stdout);

    // Complete MCP initialize so the server is warm and startup identity is captured.
    writeln!(
        stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "stale-test", "version": "1.0"}
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut init_line = String::new();
    stdout_reader.read_line(&mut init_line).unwrap();
    let init_resp: serde_json::Value = serde_json::from_str(init_line.trim()).unwrap();
    assert!(
        init_resp.get("result").is_some(),
        "init failed: {init_resp}"
    );

    // Atomically replace `live_bin` with a binary that does not start, so the server cannot
    // switch to it and has to keep serving as a stale client.
    let replacement = bin_dir.path().join("pleb-live.next");
    std::fs::write(&replacement, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&replacement, &live_bin).unwrap();

    // Part A: Mock upgraded daemon with same PROTOCOL_VERSION but different build_id.
    let sock = socket_path(dir.path());
    let listener = UnixListener::bind(&sock).unwrap();
    let saw_shutdown = Arc::new(AtomicUsize::new(0));
    let saw_first_build_id = Arc::new(AtomicUsize::new(0));
    let saw_compat_retry = Arc::new(AtomicUsize::new(0));
    let shut_c = Arc::clone(&saw_shutdown);
    let first_c = Arc::clone(&saw_first_build_id);
    let retry_c = Arc::clone(&saw_compat_retry);
    let mock_compat = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            match val["op"].as_str().unwrap_or("") {
                "shutdown" => {
                    shut_c.fetch_add(1, Ordering::AcqRel);
                    let hdr = DaemonResponseHeader::ok_empty();
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.flush().await;
                    break;
                }
                "http_get" => {
                    let expected_bid = val.get("expected_build_id").and_then(|v| v.as_str());
                    if expected_bid != Some("upgraded-build-v999") {
                        assert!(
                            expected_bid.is_some(),
                            "initial request must carry client build_id"
                        );
                        first_c.fetch_add(1, Ordering::AcqRel);
                        let mut hdr =
                            DaemonResponseHeader::version_mismatch("daemon version mismatch");
                        hdr.build_id = "upgraded-build-v999".to_string();
                        let mut enc = serde_json::to_string(&hdr).unwrap();
                        enc.push('\n');
                        let _ = write_half.write_all(enc.as_bytes()).await;
                        let _ = write_half.flush().await;
                    } else {
                        assert_eq!(
                            val.get("expected_protocol_version")
                                .and_then(|v| v.as_u64()),
                            Some(u64::from(pleb::daemon::PROTOCOL_VERSION))
                        );
                        retry_c.fetch_add(1, Ordering::AcqRel);
                        let body = b"<html><body><h1>Upgraded Daemon OK</h1><p>Served without restart.</p></body></html>";
                        let mut hdr = DaemonResponseHeader::ok_empty();
                        hdr.build_id = "upgraded-build-v999".to_string();
                        hdr.status_code = Some(200);
                        hdr.final_url = Some("http://127.0.0.1:9/upgraded-test".to_string());
                        hdr.content_type = Some("text/html; charset=utf-8".to_string());
                        hdr.body_bytes = body.len();
                        let mut enc = serde_json::to_string(&hdr).unwrap();
                        enc.push('\n');
                        let _ = write_half.write_all(enc.as_bytes()).await;
                        let _ = write_half.write_all(body).await;
                        let _ = write_half.flush().await;
                        break;
                    }
                }
                _ => {
                    let mut hdr = DaemonResponseHeader::err("unexpected op", None, None);
                    hdr.build_id = "upgraded-build-v999".to_string();
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.flush().await;
                }
            }
        }
    });

    writeln!(
        stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": "http://127.0.0.1:9/upgraded-test",
                    "no_cache": true
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let call_line = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        stdout_reader.read_line(&mut line).unwrap();
        (stdout_reader, line)
    })
    .await
    .unwrap();
    let (mut stdout_reader, call_line) = call_line;
    let call_resp: serde_json::Value = serde_json::from_str(call_line.trim()).unwrap();
    assert_eq!(
        saw_shutdown.load(Ordering::Acquire),
        0,
        "stale MCP process must never stop an upgraded daemon"
    );
    assert_eq!(saw_first_build_id.load(Ordering::Acquire), 1);
    assert_eq!(saw_compat_retry.load(Ordering::Acquire), 1);
    let call_text = call_resp.to_string();
    assert!(
        call_text.contains("Upgraded Daemon OK"),
        "expected stale MCP fetch to succeed via protocol-compatible daemon: {call_resp}"
    );
    let _ = mock_compat.await;
    let _ = std::fs::remove_file(&sock);

    // Part B: Mock upgraded daemon with an INCOMPATIBLE protocol version.
    // Keep listening across a bounded observation window so any attempted shutdown is observed.
    let listener2 = UnixListener::bind(&sock).unwrap();
    let shut2 = Arc::clone(&saw_shutdown);
    let incompat_reqs = Arc::new(AtomicUsize::new(0));
    let incompat_reqs_c = Arc::clone(&incompat_reqs);
    let mock_incompat = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let Ok(Ok((stream, _))) =
                tokio::time::timeout(Duration::from_millis(250), listener2.accept()).await
            else {
                if incompat_reqs_c.load(Ordering::Acquire) > 0 {
                    break;
                }
                continue;
            };
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            if val["op"] == "shutdown" {
                shut2.fetch_add(1, Ordering::AcqRel);
                let hdr = DaemonResponseHeader::ok_empty();
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
                break;
            }
            incompat_reqs_c.fetch_add(1, Ordering::AcqRel);
            let mut hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
            hdr.protocol_version = pleb::daemon::PROTOCOL_VERSION + 1;
            hdr.build_id = "future-build-v7".to_string();
            let mut enc = serde_json::to_string(&hdr).unwrap();
            enc.push('\n');
            let _ = write_half.write_all(enc.as_bytes()).await;
            let _ = write_half.flush().await;
        }
    });

    writeln!(
        stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": "http://127.0.0.1:9/future-proto",
                    "no_cache": true
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let (mut stdout_reader, call2_line) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            stdout_reader.read_line(&mut line).unwrap();
            (stdout_reader, line)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let _ = mock_incompat.await;
    let call2_resp: serde_json::Value = serde_json::from_str(call2_line.trim()).unwrap();
    assert_eq!(
        saw_shutdown.load(Ordering::Acquire),
        0,
        "stale MCP process must never stop an incompatible newer daemon"
    );
    assert_eq!(incompat_reqs.load(Ordering::Acquire), 1);
    assert_eq!(call2_resp["result"]["isError"], serde_json::json!(true));
    assert_eq!(
        call2_resp["result"]["structuredContent"]["kind"],
        serde_json::json!("transport"),
        "HTTP daemon incompatibility must NOT be misclassified as cef_unavailable: {call2_resp}"
    );
    let call2_text = call2_resp.to_string().to_lowercase();
    assert!(
        call2_text.contains("restart")
            && call2_text.contains("replaced on disk")
            && !call2_text.contains("cef renderer unavailable"),
        "expected actionable transport restart message for incompatible daemon, got: {call2_resp}"
    );
    let _ = std::fs::remove_file(&sock);

    // Part C: Legacy protocol-6 daemon lacking `cef_policy_revision` must NOT receive a CEF
    // retry and must NOT be stopped; typed ProtocolMismatch prevents CEF escalation retries.
    let listener3 = UnixListener::bind(&sock).unwrap();
    let shut3 = Arc::clone(&saw_shutdown);
    let cef_reqs = Arc::new(AtomicUsize::new(0));
    let cef_reqs_c = Arc::clone(&cef_reqs);
    // Provide a valid marker file in state_dir/cef so MCP enters the CEF render path.
    let fake_cef = dir.path().join("cef/pleb-renderer");
    std::fs::create_dir_all(fake_cef.parent().unwrap()).unwrap();
    std::fs::write(
        &fake_cef,
        "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_cef, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mock_legacy_cef = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let Ok(Ok((stream, _))) =
                tokio::time::timeout(Duration::from_millis(250), listener3.accept()).await
            else {
                if cef_reqs_c.load(Ordering::Acquire) > 0 {
                    break;
                }
                continue;
            };
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            if val["op"] == "shutdown" {
                shut3.fetch_add(1, Ordering::AcqRel);
                break;
            }
            cef_reqs_c.fetch_add(1, Ordering::AcqRel);
            let mut hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
            hdr.build_id = "legacy-rc6-build".to_string();
            hdr.cef_policy_revision = None;
            hdr.cronet_enabled = None;
            let mut enc = serde_json::to_string(&hdr).unwrap();
            enc.push('\n');
            let _ = write_half.write_all(enc.as_bytes()).await;
            let _ = write_half.flush().await;
        }
    });

    writeln!(
        stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": "http://127.0.0.1:9/legacy-cef",
                    "render": "cef",
                    "no_cache": true
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let call3_line = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            stdout_reader.read_line(&mut line).unwrap();
            line
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let _ = mock_legacy_cef.await;
    let call3_resp: serde_json::Value = serde_json::from_str(call3_line.trim()).unwrap();
    assert_eq!(
        saw_shutdown.load(Ordering::Acquire),
        0,
        "stale MCP must never stop a legacy daemon on CEF policy mismatch"
    );
    assert_eq!(
        cef_reqs.load(Ordering::Acquire),
        1,
        "typed ProtocolMismatch must prevent CEF escalation retries (got {} requests): {call3_resp}",
        cef_reqs.load(Ordering::Acquire)
    );
    assert_eq!(
        call3_resp["result"]["structuredContent"]["kind"],
        serde_json::json!("cef_unavailable"),
        "CEF daemon incompatibility should still report cef_unavailable: {call3_resp}"
    );
    let call3_text = call3_resp.to_string().to_lowercase();
    assert!(
        call3_text.contains("restart") && call3_text.contains("incompatible"),
        "expected actionable restart/incompatible message for legacy CEF daemon, got: {call3_resp}"
    );

    drop(stdin);
    let _ = child.wait();
}

#[tokio::test]
async fn conditional_shutdown_rejects_mismatched_build_id_without_stopping_daemon() {
    let dir = TempStateDir::new();
    let state_dir = dir.path().to_path_buf();
    let handle = tokio::spawn(async move {
        let _ = run_daemon(state_dir, Duration::from_secs(30), false).await;
    });
    wait_for_ping(dir.path()).await;
    let initial = daemon_ping(dir.path()).await.unwrap();

    // Send Shutdown expecting a different build_id -> daemon must refuse and stay alive.
    let sock = socket_path(dir.path());
    let mut stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let req = serde_json::to_string(&pleb::daemon::DaemonRequest::Shutdown {
        expected_build_id: Some("wrong-build-id".to_string()),
    })
    .unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.write_all(b"\n").await.unwrap();
    stream.flush().await.unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).await.unwrap();
    let hdr: DaemonResponseHeader = serde_json::from_str(line.trim()).unwrap();
    assert!(!hdr.ok);
    assert_eq!(
        hdr.error_kind,
        Some(pleb::transport::TransportErrorKind::ProtocolMismatch)
    );

    let after = daemon_ping(dir.path()).await.unwrap();
    assert_eq!(after.pid, initial.pid, "daemon must remain alive");

    // Unconditional explicit stop still succeeds cleanly.
    assert!(daemon_stop(dir.path()).await.unwrap());
    let _ = handle.await;
}

#[tokio::test]
async fn explicit_daemon_stop_propagates_non_ok_error_instead_of_claiming_not_running() {
    let dir = TempStateDir::new();
    let sock = socket_path(dir.path());
    let listener = UnixListener::bind(&sock).unwrap();

    let mock_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let _ = reader.read_line(&mut line).await;
        let hdr = DaemonResponseHeader::err(
            "daemon busy (too many concurrent connections)",
            Some(pleb::transport::TransportErrorKind::Network),
            None,
        );
        let mut enc = serde_json::to_string(&hdr).unwrap();
        enc.push('\n');
        let _ = write_half.write_all(enc.as_bytes()).await;
        let _ = write_half.flush().await;
    });

    let err = daemon_stop(dir.path())
        .await
        .expect_err("explicit daemon_stop must fail on non-OK daemon response");
    assert!(
        err.to_string().contains("daemon busy"),
        "unexpected error: {err:#}"
    );
    let _ = mock_task.await;
}

#[tokio::test]
async fn daemon_does_not_replay_already_executed_mismatched_response_or_truncated_body() {
    // Part 1: Legacy daemon ignores expected_build_id and already executed a compatible ok=true
    // response -> current client stops the stale daemon but does NOT replay the HTTP request.
    let dir = TempStateDir::new();
    let sock = socket_path(dir.path());
    let listener = UnixListener::bind(&sock).unwrap();
    let http_reqs = Arc::new(AtomicUsize::new(0));
    let saw_shutdown = Arc::new(AtomicUsize::new(0));
    let http_reqs_c = Arc::clone(&http_reqs);
    let shut_c = Arc::clone(&saw_shutdown);
    let sock_c = sock.clone();

    let mock_legacy = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            if val["op"] == "shutdown" {
                shut_c.fetch_add(1, Ordering::AcqRel);
                let mut hdr = DaemonResponseHeader::ok_empty();
                hdr.build_id = "legacy-already-exec".to_string();
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
                drop(listener);
                let _ = std::fs::remove_file(&sock_c);
                break;
            } else {
                http_reqs_c.fetch_add(1, Ordering::AcqRel);
                let body = b"already-executed-once";
                let mut hdr = DaemonResponseHeader::ok_empty();
                hdr.build_id = "legacy-already-exec".to_string();
                hdr.status_code = Some(200);
                hdr.final_url = Some("http://127.0.0.1:9/once".to_string());
                hdr.body_bytes = body.len();
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.write_all(body).await;
                let _ = write_half.flush().await;
            }
        }
    });

    let resp = daemon_http_get_with_executable(
        dir.path(),
        None,
        Duration::from_secs(5),
        1024 * 1024,
        Duration::from_secs(5),
        false,
        "http://127.0.0.1:9/once",
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap();
    let _ = mock_legacy.await;
    assert_eq!(resp.text(), "already-executed-once");
    assert_eq!(
        saw_shutdown.load(Ordering::Acquire),
        1,
        "stale daemon should still be stopped"
    );
    assert_eq!(
        http_reqs.load(Ordering::Acquire),
        1,
        "already-executed mismatched response must never be replayed"
    );

    // Part 2: Daemon sends header claiming 64 body bytes, then drops mid-body after 10 bytes ->
    // client must NOT replay the request on partial-body UnexpectedEof.
    let dir2 = TempStateDir::new();
    let sock2 = socket_path(dir2.path());
    let listener2 = UnixListener::bind(&sock2).unwrap();
    let trunc_reqs = Arc::new(AtomicUsize::new(0));
    let trunc_reqs_c = Arc::clone(&trunc_reqs);
    let mock_trunc = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let Ok(Ok((stream, _))) =
                tokio::time::timeout(Duration::from_millis(200), listener2.accept()).await
            else {
                if trunc_reqs_c.load(Ordering::Acquire) > 0 {
                    break;
                }
                continue;
            };
            trunc_reqs_c.fetch_add(1, Ordering::AcqRel);
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let mut hdr = DaemonResponseHeader::ok_empty();
            hdr.status_code = Some(200);
            hdr.final_url = Some("http://127.0.0.1:9/trunc".to_string());
            hdr.body_bytes = 64;
            let mut enc = serde_json::to_string(&hdr).unwrap();
            enc.push('\n');
            let _ = write_half.write_all(enc.as_bytes()).await;
            let _ = write_half.write_all(b"partial-10").await;
            let _ = write_half.flush().await;
            drop(write_half);
        }
    });

    let err = daemon_http_get_with_executable(
        dir2.path(),
        None,
        Duration::from_secs(5),
        1024 * 1024,
        Duration::from_secs(5),
        false,
        "http://127.0.0.1:9/trunc",
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .expect_err("truncated daemon body must fail");
    let _ = mock_trunc.await;
    assert_eq!(
        trunc_reqs.load(Ordering::Acquire),
        1,
        "partial-body UnexpectedEof must never trigger replay: {err:#}"
    );
    assert!(err.to_string().contains("mid-response body"), "{err:#}");
}

#[tokio::test]
async fn homebrew_symlink_retarget_refuses_auto_spawn_even_when_old_cellar_binary_exists() {
    use std::io::{BufRead as _, Write as _};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    let dir = TempStateDir::new();
    let prefix = TempStateDir::new();
    let shadow_dir = prefix.path().join("shadow");
    let cellar_v1 = prefix.path().join("Cellar/pleb/1.0.0/bin");
    let cellar_v2 = prefix.path().join("Cellar/pleb/1.0.1/bin");
    let bin_dir = prefix.path().join("bin");
    std::fs::create_dir_all(&shadow_dir).unwrap();
    std::fs::create_dir_all(&cellar_v1).unwrap();
    std::fs::create_dir_all(&cellar_v2).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();

    // Place a non-executable `pleb` file ahead of `bin_dir` in PATH to ensure bare `argv[0]`
    // lookup skips non-executable shadows and still captures the Homebrew symlink.
    let shadow_file = shadow_dir.join("pleb");
    std::fs::write(&shadow_file, b"non-executable shadow").unwrap();
    std::fs::set_permissions(&shadow_file, std::fs::Permissions::from_mode(0o644)).unwrap();

    let v1_bin = cellar_v1.join("pleb");
    let v2_bin = cellar_v2.join("pleb");
    std::fs::copy(env!("CARGO_BIN_EXE_pleb"), &v1_bin).unwrap();
    // v2 does not start, so the server keeps running v1 and must refuse to spawn from it.
    std::fs::write(&v2_bin, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&v1_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&v2_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let symlink_bin = bin_dir.join("pleb");
    std::os::unix::fs::symlink(&v1_bin, &symlink_bin).unwrap();

    let mut path_entries = vec![shadow_dir, bin_dir.clone()];
    if let Some(existing_path) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing_path));
    }
    let test_path = std::env::join_paths(path_entries).unwrap();

    // Launch with bare `argv[0] = "pleb"` and `PATH = "<shadow_dir>:<bin_dir>:..."` (exact
    // shell invocation semantics when a non-executable `pleb` shadows the Homebrew symlink).
    let mut child = Command::new(&symlink_bin)
        .arg0("pleb")
        .arg("--state-dir")
        .arg(dir.path())
        .arg("mcp")
        .env("PATH", &test_path)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_DAEMON_EXECUTABLE")
        .env_remove("PLEB_NO_DAEMON")
        .env_remove("PLEB_PROXY")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout_reader = std::io::BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "brew-test", "version": "1.0"}
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut init_line = String::new();
    stdout_reader.read_line(&mut init_line).unwrap();
    let init_resp: serde_json::Value = serde_json::from_str(init_line.trim()).unwrap();
    assert!(
        init_resp.get("result").is_some(),
        "init failed: {init_resp}"
    );

    // Simulate `brew upgrade`: retarget `bin/pleb` symlink to v2 while leaving v1 Cellar binary intact!
    let next_link = bin_dir.join("pleb.next");
    std::os::unix::fs::symlink(&v2_bin, &next_link).unwrap();
    std::fs::rename(&next_link, &symlink_bin).unwrap();
    assert!(v1_bin.exists(), "old Cellar binary must remain on disk");

    // No daemon is running. Calling pleb_fetch must refuse to auto-spawn the obsolete v1 Cellar binary.
    writeln!(
        stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "pleb_fetch",
                "arguments": {
                    "url": "http://127.0.0.1:9/no-spawn",
                    "no_cache": true
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let call_line = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            stdout_reader.read_line(&mut line).unwrap();
            line
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let call_resp: serde_json::Value = serde_json::from_str(call_line.trim()).unwrap();
    assert_eq!(call_resp["result"]["isError"], serde_json::json!(true));
    assert_eq!(
        call_resp["result"]["structuredContent"]["kind"],
        serde_json::json!("transport"),
        "refused stale auto-spawn must report transport error, got: {call_resp}"
    );
    let call_text = call_resp.to_string().to_lowercase();
    assert!(
        call_text.contains("replaced on disk") && call_text.contains("restart"),
        "expected actionable restart message, got: {call_resp}"
    );
    assert!(
        !pleb::daemon::is_daemon_running(dir.path()) && !socket_path(dir.path()).exists(),
        "stale Homebrew client must never auto-spawn an obsolete Cellar binary"
    );

    drop(stdin);
    let _ = child.wait();
}

#[tokio::test]
async fn foreground_json_daemon_run_suppresses_plain_text_lifecycle_info() {
    use std::process::{Command, Stdio};

    let dir = TempStateDir::new();
    let child = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .arg("--state-dir")
        .arg(dir.path())
        .arg("--json")
        .arg("daemon")
        .arg("run")
        .arg("--daemon-idle-timeout")
        .arg("30")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    wait_for_ping(dir.path()).await;
    assert!(daemon_stop(dir.path()).await.unwrap());
    let output = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.trim().is_empty(),
        "foreground `--json daemon run` must suppress plain-text INFO logs on stderr, got: {stderr}"
    );
}

#[tokio::test]
async fn cef_fetch_never_retries_truncated_daemon_header_truncated_body_or_post_exec_mismatch() {
    use pleb::context::{RuntimeConfig, RuntimeContext};
    use pleb::fetch::{fetch_document, FetchOptions};
    use pleb::policy::RenderMode;

    // Helper: creates a fake marked CEF binary in state_dir/cef so fetch_url discovers a valid
    // local renderer marker and routes RenderMode::Cef through the daemon socket (when
    // cef_renderer_executable is None).
    let write_marked_cef = |state_dir: &Path| {
        let fake_cef = state_dir.join("cef/pleb-renderer");
        std::fs::create_dir_all(fake_cef.parent().unwrap()).unwrap();
        std::fs::write(
            &fake_cef,
            "#!/bin/sh\n# PLEB_RENDERER_PROTOCOL=v6-meta\n# PLEB_RENDERER_SANDBOX=sandbox-v1\n# PLEB_RENDERER_POLICY=egress-v1\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_cef, std::fs::Permissions::from_mode(0o755)).unwrap();
    };

    // Case 1: Truncated CEF response body (valid header declaring 64 bytes, only 10 written).
    {
        let dir = TempStateDir::new();
        write_marked_cef(dir.path());
        let sock = socket_path(dir.path());
        let listener = UnixListener::bind(&sock).unwrap();
        let rpc_count = Arc::new(AtomicUsize::new(0));
        let rpc_count_c = Arc::clone(&rpc_count);
        let mock = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < deadline {
                let Ok(Ok((stream, _))) =
                    tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
                else {
                    if rpc_count_c.load(Ordering::Acquire) > 0 {
                        break;
                    }
                    continue;
                };
                rpc_count_c.fetch_add(1, Ordering::AcqRel);
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let mut hdr = DaemonResponseHeader::ok_empty();
                hdr.status_code = Some(200);
                hdr.final_url = Some("http://127.0.0.1:9/cef-trunc-body".to_string());
                hdr.body_bytes = 64;
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.write_all(b"partial-10").await;
                let _ = write_half.flush().await;
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: true,
            cef_timeout: Duration::from_secs(10),
            daemon_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
            ..Default::default()
        })
        .unwrap();
        let opts = FetchOptions {
            render: RenderMode::Cef,
            no_cache: true,
            ..Default::default()
        };
        let err = fetch_document(&ctx, "http://127.0.0.1:9/cef-trunc-body", &opts)
            .await
            .expect_err("truncated CEF daemon body must fail");
        let _ = mock.await;
        assert_eq!(
            rpc_count.load(Ordering::Acquire),
            1,
            "CEF acquisition must NOT retry truncated daemon body (got {} RPCs): {err:?}",
            rpc_count.load(Ordering::Acquire)
        );
    }

    // Case 2: Truncated CEF response header (partial JSON without newline).
    {
        let dir = TempStateDir::new();
        write_marked_cef(dir.path());
        let sock = socket_path(dir.path());
        let listener = UnixListener::bind(&sock).unwrap();
        let rpc_count = Arc::new(AtomicUsize::new(0));
        let rpc_count_c = Arc::clone(&rpc_count);
        let mock = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < deadline {
                let Ok(Ok((stream, _))) =
                    tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
                else {
                    if rpc_count_c.load(Ordering::Acquire) > 0 {
                        break;
                    }
                    continue;
                };
                rpc_count_c.fetch_add(1, Ordering::AcqRel);
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let _ = write_half
                    .write_all(b"{\"ok\":true,\"status_code\":200")
                    .await;
                let _ = write_half.flush().await;
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: true,
            cef_timeout: Duration::from_secs(10),
            daemon_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
            ..Default::default()
        })
        .unwrap();
        let opts = FetchOptions {
            render: RenderMode::Cef,
            no_cache: true,
            ..Default::default()
        };
        let err = fetch_document(&ctx, "http://127.0.0.1:9/cef-trunc-hdr", &opts)
            .await
            .expect_err("truncated CEF daemon header must fail");
        let _ = mock.await;
        assert_eq!(
            rpc_count.load(Ordering::Acquire),
            1,
            "CEF acquisition must NOT retry truncated daemon header (got {} RPCs): {err:?}",
            rpc_count.load(Ordering::Acquire)
        );
    }

    // Case 3: Post-execution CEF ProtocolMismatch (version_rejected_before_exec == false) from a
    // mismatched build stops the stale daemon WITHOUT replaying the CEF render.
    {
        let dir = TempStateDir::new();
        write_marked_cef(dir.path());
        let sock = socket_path(dir.path());
        let listener = UnixListener::bind(&sock).unwrap();
        let cef_count = Arc::new(AtomicUsize::new(0));
        let shut_count = Arc::new(AtomicUsize::new(0));
        let cef_count_c = Arc::clone(&cef_count);
        let shut_count_c = Arc::clone(&shut_count);
        let sock_c = sock.clone();
        let mock = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                if val["op"] == "shutdown" {
                    shut_count_c.fetch_add(1, Ordering::AcqRel);
                    let mut hdr = DaemonResponseHeader::ok_empty();
                    hdr.build_id = "legacy-post-exec-build".to_string();
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.flush().await;
                    drop(listener);
                    let _ = std::fs::remove_file(&sock_c);
                    break;
                } else {
                    cef_count_c.fetch_add(1, Ordering::AcqRel);
                    let mut hdr = DaemonResponseHeader::err(
                        "renderer returned post-exec protocol mismatch",
                        Some(pleb::transport::TransportErrorKind::ProtocolMismatch),
                        None,
                    );
                    hdr.build_id = "legacy-post-exec-build".to_string();
                    assert!(!hdr.version_rejected_before_exec);
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.flush().await;
                }
            }
        });

        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: dir.path().to_path_buf(),
            use_daemon: true,
            cef_timeout: Duration::from_secs(10),
            daemon_executable: Some(PathBuf::from(env!("CARGO_BIN_EXE_pleb"))),
            ..Default::default()
        })
        .unwrap();
        let opts = FetchOptions {
            render: RenderMode::Cef,
            no_cache: true,
            ..Default::default()
        };
        let err = fetch_document(&ctx, "http://127.0.0.1:9/cef-post-exec", &opts)
            .await
            .expect_err("post-exec CEF protocol mismatch must fail without replaying");
        let _ = mock.await;
        assert_eq!(shut_count.load(Ordering::Acquire), 1);
        assert_eq!(
            cef_count.load(Ordering::Acquire),
            1,
            "post-exec ProtocolMismatch without version_rejected_before_exec must never replay: {err:?}"
        );
    }
}

#[tokio::test]
async fn live_distinct_binary_daemon_reuse_and_handoff_rules() {
    let (base, _) = spawn_daemon_test_server().await;

    // Case 1: Live, capability-compatible distinct binary that is busy or freshly started is
    // reused via pinned build_id without sending rpc_shutdown (prevents dual-binary ping-pong).
    {
        let dir = TempStateDir::new();
        let sock = socket_path(dir.path());
        let listener = UnixListener::bind(&sock).unwrap();
        let saw_shutdown = Arc::new(AtomicUsize::new(0));
        let saw_http = Arc::new(AtomicUsize::new(0));
        let saw_shutdown_c = Arc::clone(&saw_shutdown);
        let saw_http_c = Arc::clone(&saw_http);
        let target_url = format!("{base}/fast-a");
        let target_url_c = target_url.clone();

        let mock = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                if val["op"] == "shutdown" {
                    saw_shutdown_c.fetch_add(1, Ordering::AcqRel);
                    let hdr = DaemonResponseHeader::ok_empty();
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.flush().await;
                    break;
                }
                let idx = saw_http_c.fetch_add(1, Ordering::AcqRel);
                if idx == 0 {
                    assert_eq!(val["expected_build_id"], BUILD_ID);
                    let mut hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
                    hdr.build_id = "other-live-build".to_string();
                    hdr.active_requests = Some(1);
                    hdr.uptime_secs = Some(2);
                    hdr.daemon_exe_current = Some(true);
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.flush().await;
                } else {
                    assert_eq!(val["expected_build_id"], "other-live-build");
                    let body = b"from-other-live";
                    let mut hdr = DaemonResponseHeader::ok_empty();
                    hdr.build_id = "other-live-build".to_string();
                    hdr.status_code = Some(200);
                    hdr.final_url = Some(target_url_c.clone());
                    hdr.content_type = Some("text/plain".to_string());
                    hdr.body_bytes = body.len();
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.write_all(body).await;
                    let _ = write_half.flush().await;
                }
            }
        });

        let resp = daemon_http_get_with_executable(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(5),
            false,
            &target_url,
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .expect("live compatible daemon should be reused without shutdown");
        let _ = mock.await;
        assert_eq!(resp.body, b"from-other-live");
        assert_eq!(saw_shutdown.load(Ordering::Acquire), 0);
        assert_eq!(saw_http.load(Ordering::Acquire), 2);
    }

    // Case 2: Replaced on-disk daemon (daemon_exe_current == Some(false)) still restarts
    // immediately even when busy and freshly started (in-place upgrade invariant).
    {
        let dir = TempStateDir::new();
        let sock = socket_path(dir.path());
        let listener = UnixListener::bind(&sock).unwrap();
        let saw_shutdown = Arc::new(AtomicUsize::new(0));
        let saw_shutdown_c = Arc::clone(&saw_shutdown);
        let sock_c = sock.clone();

        let mock = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                if val["op"] == "shutdown" {
                    saw_shutdown_c.fetch_add(1, Ordering::AcqRel);
                    let mut hdr = DaemonResponseHeader::ok_empty();
                    hdr.build_id = "replaced-old-build".to_string();
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.flush().await;
                    drop(listener);
                    let _ = std::fs::remove_file(&sock_c);
                    break;
                }
                let mut hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
                hdr.build_id = "replaced-old-build".to_string();
                hdr.active_requests = Some(3);
                hdr.uptime_secs = Some(1);
                hdr.daemon_exe_current = Some(false);
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
            }
        });

        let resp = daemon_http_get_with_executable(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(5),
            false,
            &format!("{base}/fast-a"),
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .expect("replaced on-disk daemon must restart and succeed");
        let _ = mock.await;
        assert_eq!(resp.body, b"alpha");
        assert_eq!(saw_shutdown.load(Ordering::Acquire), 1);
        let _ = daemon_stop(dir.path()).await;
    }

    // Case 3: Live distinct binary with incompatible capabilities (cronet mismatch) restarts
    // even when busy and freshly started.
    {
        let dir = TempStateDir::new();
        let sock = socket_path(dir.path());
        let listener = UnixListener::bind(&sock).unwrap();
        let saw_shutdown = Arc::new(AtomicUsize::new(0));
        let saw_shutdown_c = Arc::clone(&saw_shutdown);
        let sock_c = sock.clone();

        let mock = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                if val["op"] == "shutdown" {
                    saw_shutdown_c.fetch_add(1, Ordering::AcqRel);
                    let mut hdr = DaemonResponseHeader::ok_empty();
                    hdr.build_id = "incompat-live-build".to_string();
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.flush().await;
                    drop(listener);
                    let _ = std::fs::remove_file(&sock_c);
                    break;
                }
                let mut hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
                hdr.build_id = "incompat-live-build".to_string();
                hdr.cronet_enabled = Some(!cfg!(feature = "cronet"));
                hdr.active_requests = Some(2);
                hdr.uptime_secs = Some(1);
                hdr.daemon_exe_current = Some(true);
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
            }
        });

        let resp = daemon_http_get_with_executable(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(5),
            false,
            &format!("{base}/fast-a"),
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .expect("incompatible live daemon must restart and succeed");
        let _ = mock.await;
        assert_eq!(resp.body, b"alpha");
        assert_eq!(saw_shutdown.load(Ordering::Acquire), 1);
        let _ = daemon_stop(dir.path()).await;
    }

    // Case 4: Idle live distinct binary past the 30s handoff grace performs a clean one-way
    // handoff (restarts to current build without draining active requests).
    {
        let dir = TempStateDir::new();
        let sock = socket_path(dir.path());
        let listener = UnixListener::bind(&sock).unwrap();
        let saw_shutdown = Arc::new(AtomicUsize::new(0));
        let saw_shutdown_c = Arc::clone(&saw_shutdown);
        let sock_c = sock.clone();

        let mock = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                if val["op"] == "shutdown" {
                    saw_shutdown_c.fetch_add(1, Ordering::AcqRel);
                    let mut hdr = DaemonResponseHeader::ok_empty();
                    hdr.build_id = "idle-other-live".to_string();
                    let mut enc = serde_json::to_string(&hdr).unwrap();
                    enc.push('\n');
                    let _ = write_half.write_all(enc.as_bytes()).await;
                    let _ = write_half.flush().await;
                    drop(listener);
                    let _ = std::fs::remove_file(&sock_c);
                    break;
                }
                let mut hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
                hdr.build_id = "idle-other-live".to_string();
                hdr.active_requests = Some(0);
                hdr.uptime_secs = Some(60);
                hdr.daemon_exe_current = Some(true);
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
            }
        });

        let resp = daemon_http_get_with_executable(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(5),
            false,
            &format!("{base}/fast-a"),
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .expect("idle past-grace live daemon should hand off cleanly");
        let _ = mock.await;
        assert_eq!(resp.body, b"alpha");
        assert_eq!(saw_shutdown.load(Ordering::Acquire), 1);
        let _ = daemon_stop(dir.path()).await;
    }

    // Case 5: If the live daemon exits right before our pinned retry, the client restores
    // BUILD_ID and spawns its own daemon promptly without hitting the 8s connect timeout.
    {
        let dir = TempStateDir::new();
        let sock = socket_path(dir.path());
        let listener = UnixListener::bind(&sock).unwrap();
        let sock_c = sock.clone();

        let mock = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let mut hdr = DaemonResponseHeader::version_mismatch("daemon version mismatch");
                hdr.build_id = "exiting-live-build".to_string();
                hdr.active_requests = Some(1);
                hdr.uptime_secs = Some(1);
                hdr.daemon_exe_current = Some(true);
                let mut enc = serde_json::to_string(&hdr).unwrap();
                enc.push('\n');
                let _ = write_half.write_all(enc.as_bytes()).await;
                let _ = write_half.flush().await;
            }
            drop(listener);
            let _ = std::fs::remove_file(&sock_c);
        });

        let started = Instant::now();
        let resp = daemon_http_get_with_executable(
            dir.path(),
            None,
            Duration::from_secs(5),
            1024 * 1024,
            Duration::from_secs(5),
            false,
            &format!("{base}/fast-a"),
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
        .expect("client must recover promptly if live daemon exits before pinned retry");
        let _ = mock.await;
        assert_eq!(resp.body, b"alpha");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "exiting live daemon fallback took too long: {:?}",
            started.elapsed()
        );
        let _ = daemon_stop(dir.path()).await;
    }

    // Case 6: Live server populates active_requests, uptime_secs, and daemon_exe_current on
    // pre-execution version_mismatch responses.
    {
        let dir = TempStateDir::new();
        let dir_path = dir.path().to_path_buf();
        let handle =
            tokio::spawn(async move { run_daemon(dir_path, Duration::from_secs(5), false).await });
        let _ = wait_for_ping(dir.path()).await;

        let stream = tokio::net::UnixStream::connect(socket_path(dir.path()))
            .await
            .unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let raw_req = serde_json::json!({
            "op": "http_get",
            "url": format!("{base}/fast-a"),
            "proxy": null,
            "timeout_ms": 5000,
            "max_body_bytes": 1024,
            "expected_protocol_version": PROTOCOL_VERSION,
            "expected_build_id": "synthetic-other-client"
        });
        let mut line = serde_json::to_string(&raw_req).unwrap();
        line.push('\n');
        write_half.write_all(line.as_bytes()).await.unwrap();
        write_half.flush().await.unwrap();

        let mut reader = BufReader::new(read_half);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).await.unwrap();
        let hdr: DaemonResponseHeader = serde_json::from_str(resp_line.trim()).unwrap();
        assert!(!hdr.ok);
        assert!(hdr.version_rejected_before_exec);
        assert_eq!(hdr.build_id, BUILD_ID);
        assert_eq!(hdr.active_requests, Some(0));
        assert!(hdr.uptime_secs.is_some_and(|secs| secs < 30));
        assert_eq!(hdr.daemon_exe_current, Some(true));

        let _ = daemon_stop(dir.path()).await;
        let _ = handle.await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn w2b_daemon_cef_pool_overlaps_isolates_crash_and_caps_across_proxies() {
    use pleb::daemon::daemon_cef_render;
    use pleb::transport::cef::{CefRenderOptions, DEFAULT_DISK_CACHE_SIZE_BYTES};
    use pleb::transport::{transport_error_kind, TransportErrorKind};

    let dir = TempStateDir::new();
    let cef_dir = dir.path().join("cef");
    std::fs::create_dir_all(&cef_dir).unwrap();
    let renderer_bin = cef_dir.join("pleb-renderer");
    let events_log = dir.path().join("cef-events.jsonl");
    let active_lock = dir.path().join("cef-active.lock");
    let active_file = dir.path().join("cef-active.count");
    let max_active_file = dir.path().join("cef-max-active.count");
    let overlap_dir = dir.path().join("overlap-barrier");
    std::fs::create_dir_all(&overlap_dir).unwrap();

    // Mock lifecycle-v1 renderer tracking concurrent active renders via flock,
    // logging argv (cache-dir + disk-cache-size), and supporting /sleep, /crash,
    // and /healthy endpoints.
    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v1
# PLEB_RENDERER_LIFECYCLE=lifecycle-v1
import fcntl, json, os, sys, time

events_log = {events_log:?}
lock_path = {active_lock:?}
active_path = {active_file:?}
max_path = {max_active_file:?}
overlap_dir = {overlap_dir:?}

def record_event(obj):
    with open(lock_path, "a+") as lf:
        fcntl.flock(lf, fcntl.LOCK_EX)
        with open(events_log, "a") as ef:
            ef.write(json.dumps(obj) + "\n")

def adjust_active(delta):
    with open(lock_path, "a+") as lf:
        fcntl.flock(lf, fcntl.LOCK_EX)
        cur = 0
        if os.path.exists(active_path):
            cur = int(open(active_path).read().strip() or "0")
        cur += delta
        with open(active_path, "w") as af:
            af.write(str(cur))
        prev_max = 0
        if os.path.exists(max_path):
            prev_max = int(open(max_path).read().strip() or "0")
        if cur > prev_max:
            with open(max_path, "w") as mf:
                mf.write(str(cur))
        return cur

record_event({{"event": "launch", "pid": os.getpid(), "args": sys.argv[1:]}})
sys.stdout.write(json.dumps({{
    "ready": True,
    "protocol": "v6-meta",
    "sandbox_capability": "sandbox-v1",
    "policy_revision": "egress-v1",
    "lifecycle_capability": "lifecycle-v1",
    "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}},
    "error": None,
    "error_kind": None,
}}) + "\n")
sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    req = json.loads(line)
    url = req["url"]
    if url.endswith("/reset-counters"):
        with open(lock_path, "a+") as lf:
            fcntl.flock(lf, fcntl.LOCK_EX)
            with open(active_path, "w") as af:
                af.write("0")
            with open(max_path, "w") as mf:
                mf.write("0")
        html = b"<html><body>reset</body></html>"
        hdr = {{"status_code": 200, "final_url": url, "html_bytes": len(html), "error": None}}
        sys.stdout.write(json.dumps(hdr) + "\n")
        sys.stdout.flush()
        sys.stdout.buffer.write(html)
        sys.stdout.buffer.flush()
        continue

    cur = adjust_active(1)
    record_event({{"event": "start", "pid": os.getpid(), "url": url, "active": cur, "args": sys.argv[1:]}})
    try:
        if url.endswith("/overlap"):
            marker = os.path.join(overlap_dir, str(os.getpid()))
            with open(marker, "w") as mf:
                mf.write("ready\n")
            deadline = time.monotonic() + 3.0
            while len(os.listdir(overlap_dir)) < 2 and time.monotonic() < deadline:
                time.sleep(0.02)
            if len(os.listdir(overlap_dir)) < 2:
                hdr = {{"status_code": 504, "final_url": url, "html_bytes": 0, "error": "overlap barrier timed out", "error_kind": "timeout"}}
                sys.stdout.write(json.dumps(hdr) + "\n")
                sys.stdout.flush()
                continue
            time.sleep(0.15)
            html = ("<html><body>overlap:" + str(os.getpid()) + "</body></html>").encode()
            hdr = {{"status_code": 200, "final_url": url, "html_bytes": len(html), "error": None}}
            sys.stdout.write(json.dumps(hdr) + "\n")
            sys.stdout.flush()
            sys.stdout.buffer.write(html)
            sys.stdout.buffer.flush()
        elif url.endswith("/crash"):
            time.sleep(0.15)
            hdr = {{
                "status_code": 0,
                "final_url": url,
                "html_bytes": 0,
                "meta_bytes": 0,
                "error": "render process terminated (status=3, error_code=11)",
                "error_kind": "load_error",
                "renderer_terminated": True,
            }}
            sys.stdout.write(json.dumps(hdr) + "\n")
            sys.stdout.flush()
            break
        elif url.endswith("/healthy"):
            time.sleep(0.45)
            html = b"<html><body>healthy-slot-ok</body></html>"
            hdr = {{"status_code": 200, "final_url": url, "html_bytes": len(html), "error": None}}
            sys.stdout.write(json.dumps(hdr) + "\n")
            sys.stdout.flush()
            sys.stdout.buffer.write(html)
            sys.stdout.buffer.flush()
        elif "/cap/" in url:
            time.sleep(0.45)
            html = ("<html><body>cap:" + url + "</body></html>").encode()
            hdr = {{"status_code": 200, "final_url": url, "html_bytes": len(html), "error": None}}
            sys.stdout.write(json.dumps(hdr) + "\n")
            sys.stdout.flush()
            sys.stdout.buffer.write(html)
            sys.stdout.buffer.flush()
        else:
            html = b"<html><body>ok</body></html>"
            hdr = {{"status_code": 200, "final_url": url, "html_bytes": len(html), "error": None}}
            sys.stdout.write(json.dumps(hdr) + "\n")
            sys.stdout.flush()
            sys.stdout.buffer.write(html)
            sys.stdout.buffer.flush()
    finally:
        adjust_active(-1)
"#,
        events_log = events_log,
        active_lock = active_lock,
        active_file = active_file,
        max_active_file = max_active_file,
        overlap_dir = overlap_dir,
        platform = pleb::transport::cef::expected_platform_sandbox(),
    );
    std::fs::write(&renderer_bin, script).unwrap();
    std::fs::set_permissions(&renderer_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let dir_clone = dir.path().to_path_buf();
    let handle =
        tokio::spawn(async move { run_daemon(dir_clone, Duration::from_secs(30), false).await });
    let initial = wait_for_ping(dir.path()).await;
    assert_eq!(initial.cef_renderers_alive, 0);

    // (a) + (d): Two concurrent CEF renders on the same proxy key overlap (~1x delay),
    // receive disjoint leased slot-{0,1} dirs with split 64 MiB disk cache budgets,
    // and report cef_renderers_alive == 2 while running.
    let expected_slot_cache = format!("--disk-cache-size={}", DEFAULT_DISK_CACHE_SIZE_BYTES / 2);
    let d1 = dir.path().to_path_buf();
    let d2 = dir.path().to_path_buf();
    let start_overlap = Instant::now();
    let t1 = tokio::spawn(async move {
        daemon_cef_render(
            &d1,
            None,
            Duration::from_secs(10),
            Duration::from_secs(30),
            false,
            "https://mock.example/1/overlap",
            &CefRenderOptions::default(),
        )
        .await
    });
    let t2 = tokio::spawn(async move {
        daemon_cef_render(
            &d2,
            None,
            Duration::from_secs(10),
            Duration::from_secs(30),
            false,
            "https://mock.example/2/overlap",
            &CefRenderOptions::default(),
        )
        .await
    });

    let mut saw_two_alive = false;
    for _ in 0..100 {
        if let Some(st) = daemon_ping(dir.path()).await {
            if st.cef_renderers_alive == 2 && st.cronet_slots == 1 {
                saw_two_alive = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (r1, r2) = tokio::join!(t1, t2);
    let r1 = r1.unwrap().unwrap();
    let r2 = r2.unwrap().unwrap();
    let overlap_elapsed = start_overlap.elapsed();
    assert!(
        saw_two_alive,
        "daemon ping must report cef_renderers_alive == 2 and cronet_slots == 1 while overlapping"
    );
    assert_eq!(r1.status_code, 200);
    assert_eq!(r2.status_code, 200);
    assert!(r1.html.contains("overlap:") && r2.html.contains("overlap:"));
    assert_ne!(
        r1.html, r2.html,
        "concurrent renders must run on distinct renderer PIDs"
    );
    assert!(
        overlap_elapsed < Duration::from_secs(5),
        "barrier-synchronized overlapping renders took {overlap_elapsed:?}"
    );

    let events: Vec<serde_json::Value> = std::fs::read_to_string(&events_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let launches: Vec<&serde_json::Value> =
        events.iter().filter(|e| e["event"] == "launch").collect();
    assert_eq!(launches.len(), 2, "expected 2 launched CEF workers");
    let mut cache_dirs: Vec<String> = launches
        .iter()
        .map(|e| {
            let args = e["args"].as_array().unwrap();
            assert!(
                args.iter()
                    .any(|a| a.as_str() == Some(&expected_slot_cache)),
                "expected split budget {expected_slot_cache} in {args:?}"
            );
            args.iter()
                .find_map(|a| a.as_str()?.strip_prefix("--cache-dir=").map(str::to_string))
                .expect("expected --cache-dir arg")
        })
        .collect();
    cache_dirs.sort();
    assert_ne!(cache_dirs[0], cache_dirs[1]);
    assert!(
        cache_dirs[0].ends_with("/cef-cache/direct/slot-0")
            && cache_dirs[1].ends_with("/cef-cache/direct/slot-1"),
        "unexpected leased slot cache dirs: {cache_dirs:?}"
    );

    // (b): Crashing one slot mid-render leaves the sibling slot healthy.
    let dc = dir.path().to_path_buf();
    let dh = dir.path().to_path_buf();
    let tc = tokio::spawn(async move {
        daemon_cef_render(
            &dc,
            None,
            Duration::from_secs(10),
            Duration::from_secs(30),
            false,
            "https://mock.example/crash",
            &CefRenderOptions::default(),
        )
        .await
    });
    let th = tokio::spawn(async move {
        daemon_cef_render(
            &dh,
            None,
            Duration::from_secs(10),
            Duration::from_secs(30),
            false,
            "https://mock.example/healthy",
            &CefRenderOptions::default(),
        )
        .await
    });
    let (crash_res, healthy_res) = tokio::join!(tc, th);
    let crash_err = crash_res
        .unwrap()
        .expect_err("crash slot must return error");
    assert_eq!(
        transport_error_kind(&crash_err),
        Some(TransportErrorKind::LoadError),
        "{crash_err:?}"
    );
    let healthy = healthy_res
        .unwrap()
        .expect("healthy sibling slot must survive crash on peer slot");
    assert!(healthy.html.contains("healthy-slot-ok"));

    // Reset max-active counter via warm slot and verify subsequent render succeeds.
    let reset = daemon_cef_render(
        dir.path(),
        None,
        Duration::from_secs(5),
        Duration::from_secs(30),
        false,
        "https://mock.example/reset-counters",
        &CefRenderOptions::default(),
    )
    .await
    .unwrap();
    assert!(reset.html.contains("reset"));

    // (c): Daemon-wide cap (default 2) holds across 3 distinct proxy keys,
    // both for concurrent active renders and warm idle browsers.
    let proxies = [
        None,
        Some("http://127.0.0.1:18081"),
        Some("http://127.0.0.1:18082"),
    ];
    let mut cap_tasks = Vec::new();
    for (idx, proxy) in proxies.into_iter().enumerate() {
        let dp = dir.path().to_path_buf();
        let proxy_owned = proxy.map(str::to_string);
        cap_tasks.push(tokio::spawn(async move {
            daemon_cef_render(
                &dp,
                proxy_owned.as_deref(),
                Duration::from_secs(10),
                Duration::from_secs(30),
                false,
                &format!("https://mock.example/cap/{idx}"),
                &CefRenderOptions::default(),
            )
            .await
        }));
    }
    for _ in 0..30 {
        if let Some(st) = daemon_ping(dir.path()).await {
            assert!(
                st.cef_renderers_alive <= 2,
                "cef_renderers_alive exceeded global cap 2 across proxies: {}",
                st.cef_renderers_alive
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    for task in cap_tasks {
        let res = task.await.unwrap().unwrap();
        assert!(res.html.contains("cap:https://mock.example/cap/"));
    }
    let max_active: usize = std::fs::read_to_string(&max_active_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        max_active, 2,
        "expected global concurrency across 3 proxy keys to cap at 2, got {max_active}"
    );
    let after = daemon_ping(dir.path()).await.unwrap();
    assert!(
        after.cef_renderers_alive <= 2,
        "warm CEF browsers across 3 proxy keys must remain <= 2, got {}",
        after.cef_renderers_alive
    );

    assert!(daemon_stop(dir.path()).await.unwrap());
    let _ = handle.await;
}

/// Starts `pleb mcp` from `bin`, completes `initialize`, then hands back its pipes.
#[cfg(unix)]
fn start_upgradable_mcp(
    bin: &std::path::Path,
    state_dir: &std::path::Path,
) -> (
    std::process::Child,
    std::process::ChildStdin,
    std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
) {
    use std::io::{BufRead as _, Write as _};
    use std::process::{Command, Stdio};

    let mut child = Command::new(bin)
        .arg("--state-dir")
        .arg(state_dir)
        .arg("mcp")
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_DAEMON_EXECUTABLE")
        .env_remove("PLEB_NO_DAEMON")
        .env_remove("PLEB_PROXY")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .env_remove("RUST_LOG")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    writeln!(
        stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "upgrade-test", "version": "1.0"}
            }
        })
    )
    .unwrap();
    let init: serde_json::Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    (child, stdin, lines)
}

/// Sends every request in one write after an upgrade and checks that the same process answers
/// all of them from the new binary.
#[cfg(unix)]
fn assert_mcp_switches_binary(
    child: &mut std::process::Child,
    mut stdin: std::process::ChildStdin,
    lines: &mut std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
    state_dir: &std::path::Path,
) {
    use std::io::Write as _;

    let mut batch = String::new();
    for id in 2..=6 {
        let (name, arguments) = if id == 2 {
            (
                "pleb_fetch",
                serde_json::json!({"url": "http://127.0.0.1:9/refused", "no_cache": true}),
            )
        } else {
            ("pleb_status", serde_json::json!({}))
        };
        batch.push_str(
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            })
            .to_string(),
        );
        batch.push('\n');
    }
    stdin.write_all(batch.as_bytes()).unwrap();

    let first: serde_json::Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(
        first["method"], "notifications/tools/list_changed",
        "{first}"
    );
    let mut ids = Vec::new();
    for _ in 2..=6 {
        let reply: serde_json::Value =
            serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert!(
            reply["result"]["structuredContent"].is_object(),
            "the negotiated protocol must survive the switch: {reply}"
        );
        assert!(!reply.to_string().contains("replaced on disk"), "{reply}");
        ids.push(reply["id"].as_u64().unwrap());
    }
    ids.sort_unstable();
    assert_eq!(ids, [2, 3, 4, 5, 6]);
    assert!(child.try_wait().unwrap().is_none(), "the PID must survive");

    finish_upgraded_mcp(child, stdin, state_dir);
}

/// Closes the session and checks that the switch was logged exactly once.
#[cfg(unix)]
fn finish_upgraded_mcp(
    child: &mut std::process::Child,
    stdin: std::process::ChildStdin,
    state_dir: &std::path::Path,
) {
    use std::io::Read as _;

    drop(stdin);
    assert!(child.wait().unwrap().success());
    let mut log = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut log)
        .unwrap();
    assert_eq!(
        log.matches("switched to the replaced pleb binary").count(),
        1,
        "{log}"
    );
    let _ = std::process::Command::new(env!("CARGO_BIN_EXE_pleb"))
        .arg("--state-dir")
        .arg(state_dir)
        .args(["daemon", "stop"])
        .output();
}

#[cfg(unix)]
#[test]
fn mcp_server_switches_to_a_binary_replaced_in_place() {
    use pleb::daemon::processes::running_pleb_processes;

    let dir = TempStateDir::new();
    let bin_dir = TempStateDir::new();
    let live = bin_dir.path().join("pleb");
    std::fs::copy(env!("CARGO_BIN_EXE_pleb"), &live).unwrap();
    let (mut child, stdin, mut lines) = start_upgradable_mcp(&live, dir.path());
    let is_outdated = |pid: u32| {
        running_pleb_processes(&[])
            .outdated
            .iter()
            .any(|process| process.pid == pid)
    };
    assert!(!is_outdated(child.id()));

    let next = bin_dir.path().join("pleb.next");
    std::fs::copy(env!("CARGO_BIN_EXE_pleb"), &next).unwrap();
    std::fs::rename(&next, &live).unwrap();
    // An emulator such as Rosetta or qemu hides which binary the process runs.
    let emulated = std::fs::read_link(format!("/proc/{}/exe", child.id()))
        .is_ok_and(|exe| !exe.to_string_lossy().contains("/pleb"));
    assert_eq!(
        is_outdated(child.id()),
        !emulated,
        "doctor must see the old image"
    );

    assert_mcp_switches_binary(&mut child, stdin, &mut lines, dir.path());
}

#[cfg(unix)]
#[test]
fn mcp_server_follows_a_retargeted_symlink() {
    let dir = TempStateDir::new();
    let bin_dir = TempStateDir::new();
    let (v1, v2) = (bin_dir.path().join("v1"), bin_dir.path().join("v2"));
    for version in [&v1, &v2] {
        std::fs::create_dir(version).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_pleb"), version.join("pleb")).unwrap();
    }
    let link = bin_dir.path().join("pleb");
    std::os::unix::fs::symlink(v1.join("pleb"), &link).unwrap();
    let (mut child, stdin, mut lines) = start_upgradable_mcp(&link, dir.path());

    let next = bin_dir.path().join("next");
    std::os::unix::fs::symlink(v2.join("pleb"), &next).unwrap();
    std::fs::rename(&next, &link).unwrap();

    assert_mcp_switches_binary(&mut child, stdin, &mut lines, dir.path());
}

/// A call that arrives while an older one still runs waits for it and is then answered by the
/// new binary, instead of failing in the old one.
#[cfg(unix)]
#[test]
fn mcp_server_holds_new_calls_until_running_ones_finish() {
    use std::io::{Read as _, Write as _};
    use std::time::Duration;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/slow", listener.local_addr().unwrap());
    let (accepted, slow_call_started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut first = true;
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0u8; 4096]);
            if std::mem::take(&mut first) {
                accepted.send(()).unwrap();
                let _ = released.recv_timeout(Duration::from_secs(10));
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\nslow page",
            );
        }
    });

    let dir = TempStateDir::new();
    let bin_dir = TempStateDir::new();
    let live = bin_dir.path().join("pleb");
    std::fs::copy(env!("CARGO_BIN_EXE_pleb"), &live).unwrap();
    let (mut child, mut stdin, mut lines) = start_upgradable_mcp(&live, dir.path());
    let call = |id: u32, name: &str, arguments: serde_json::Value| {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        })
    };
    let fetch = serde_json::json!({"url": url, "no_cache": true, "source": "literal"});
    writeln!(stdin, "{}", call(2, "pleb_fetch", fetch)).unwrap();
    slow_call_started
        .recv_timeout(Duration::from_secs(20))
        .unwrap();

    let next = bin_dir.path().join("pleb.next");
    std::fs::copy(env!("CARGO_BIN_EXE_pleb"), &next).unwrap();
    std::fs::rename(&next, &live).unwrap();
    writeln!(stdin, "{}", call(3, "pleb_status", serde_json::json!({}))).unwrap();
    // Longer than the short per-message grace, so only the hold can keep call 3 waiting.
    std::thread::sleep(Duration::from_secs(1));
    release.send(()).unwrap();

    let mut next_message =
        || -> serde_json::Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
    let slow = next_message();
    assert_eq!(slow["id"], 2, "{slow}");
    assert!(slow.to_string().contains("slow page"), "{slow}");
    let switched = next_message();
    assert_eq!(
        switched["method"], "notifications/tools/list_changed",
        "{switched}"
    );
    let held = next_message();
    assert_eq!(held["id"], 3, "{held}");
    assert_eq!(
        held["result"]["structuredContent"]["build_id"],
        pleb::daemon::BUILD_ID
    );
    finish_upgraded_mcp(&mut child, stdin, dir.path());
}

#[tokio::test]
async fn spawned_daemon_is_reparented_away_from_parent_and_leaves_no_zombie() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let (base, _slow) = spawn_daemon_test_server().await;
    let dir = TempStateDir::new();
    let _resp = daemon_http_get_with_executable(
        dir.path(),
        None,
        Duration::from_secs(5),
        65_536,
        Duration::from_secs(30),
        false,
        &format!("{base}/fast-a"),
        Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
    )
    .await
    .unwrap();

    let status = wait_for_ping(dir.path()).await;
    let daemon_pid = status.pid;
    let ppid_out = std::process::Command::new("ps")
        .args(["-o", "ppid=", "-p", &daemon_pid.to_string()])
        .output()
        .unwrap();
    let ppid: u32 = String::from_utf8_lossy(&ppid_out.stdout)
        .trim()
        .parse()
        .unwrap();
    assert_ne!(
        ppid,
        std::process::id(),
        "detached daemon must be double-forked away from spawning parent (got ppid={ppid})"
    );
    if cfg!(target_os = "macos") {
        assert_eq!(ppid, 1, "on macOS detached daemon must reparent to PID 1");
    }

    assert!(daemon_stop(dir.path()).await.unwrap());
    // Wait briefly and verify no zombie remains for daemon_pid.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let stat_out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &daemon_pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&stat_out.stdout).trim().to_string();
    assert!(
        stat.is_empty() || !stat.starts_with('Z'),
        "stopped daemon pid {daemon_pid} remained zombie: stat={stat:?}"
    );
}

#[tokio::test]
async fn daemon_idle_timeout_does_not_abort_long_running_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone")
                .await;
        }
    });

    let dir = TempStateDir::new();
    let dir_srv = dir.path().to_path_buf();
    let daemon =
        tokio::spawn(async move { run_daemon(dir_srv, Duration::from_millis(200), false).await });
    wait_for_ping(dir.path()).await;

    let resp = daemon_http_get(
        dir.path(),
        None,
        Duration::from_secs(5),
        65_536,
        Duration::from_millis(200),
        false,
        &format!("{base}/slow"),
    )
    .await
    .expect("600ms request must complete despite 200ms idle timeout");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"done");

    tokio::time::timeout(Duration::from_secs(2), daemon)
        .await
        .expect("daemon must exit on idle timeout after request finishes")
        .unwrap()
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn daemon_sigterm_during_connection_churn_shuts_down_gracefully() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let dir = TempStateDir::new();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_pleb"))
        .args([
            "--state-dir",
            dir.path().to_str().unwrap(),
            "daemon",
            "run",
            "--daemon-idle-timeout",
            "30",
        ])
        .env("PLEB_NO_HOME_CEF", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let status = wait_for_ping(dir.path()).await;
    let pid = status.pid;
    assert_eq!(pid, child.id());

    let stop_churn = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_c = Arc::clone(&stop_churn);
    let dir_c = dir.path().to_path_buf();
    let churn = tokio::spawn(async move {
        while !stop_c.load(Ordering::Relaxed) {
            let _ = daemon_ping(&dir_c).await;
            tokio::task::yield_now().await;
        }
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "failed to send SIGTERM to daemon");

    let deadline = Instant::now() + Duration::from_secs(4);
    let exit_status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not exit promptly on SIGTERM during churn"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    stop_churn.store(true, Ordering::Relaxed);
    let _ = churn.await;
    assert!(exit_status.success(), "daemon exited with {exit_status:?}");
    assert!(!socket_path(dir.path()).exists());
}

#[tokio::test]
async fn client_respawns_daemon_automatically_after_shutdown_drain_completes() {
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let (base, slow) = spawn_daemon_test_server().await;
    let dir = TempStateDir::new();
    let bin = Path::new(env!("CARGO_BIN_EXE_pleb"));

    // Prime daemon #1.
    let _ = daemon_http_get_with_executable(
        dir.path(),
        None,
        Duration::from_secs(5),
        65_536,
        Duration::from_secs(30),
        false,
        &format!("{base}/fast-a"),
        Some(bin),
    )
    .await
    .unwrap();
    let daemon1 = wait_for_ping(dir.path()).await;

    // Start a ~1s in-flight request on daemon #1.
    let d1 = dir.path().to_path_buf();
    let slow_url = format!("{base}/slow");
    let req1 = tokio::spawn(async move {
        daemon_http_get_with_executable(
            &d1,
            None,
            Duration::from_secs(5),
            65_536,
            Duration::from_secs(30),
            false,
            &slow_url,
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), slow.started.notified())
        .await
        .expect("slow request reached origin");

    // Send Shutdown directly on daemon.sock so daemon #1 unlinks socket and drains.
    let mut shut_stream = tokio::net::UnixStream::connect(socket_path(dir.path()))
        .await
        .unwrap();
    shut_stream
        .write_all(b"{\"op\":\"shutdown\"}\n")
        .await
        .unwrap();
    shut_stream.flush().await.unwrap();
    let mut reader = BufReader::new(shut_stream);
    let mut line = String::new();
    let _ = reader.read_line(&mut line).await.unwrap();
    drop(reader);

    // Wait briefly until socket is unlinked while daemon #1 is still holding daemon.lock.
    for _ in 0..50 {
        if !socket_path(dir.path()).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!socket_path(dir.path()).exists());
    assert!(pleb::daemon::is_daemon_running(dir.path()));

    // Issue client request #2 DURING daemon #1's drain window.
    let d2 = dir.path().to_path_buf();
    let fast_url = format!("{base}/fast-b");
    let req2 = tokio::spawn(async move {
        daemon_http_get_with_executable(
            &d2,
            None,
            Duration::from_secs(5),
            65_536,
            Duration::from_secs(30),
            false,
            &fast_url,
            Some(Path::new(env!("CARGO_BIN_EXE_pleb"))),
        )
        .await
    });

    // Release daemon #1's in-flight request after 400ms.
    tokio::time::sleep(Duration::from_millis(400)).await;
    slow.release.notify_one();

    let r1 = req1
        .await
        .unwrap()
        .expect("in-flight request on daemon #1 succeeds");
    assert_eq!(r1.body, b"done");
    let r2 = req2
        .await
        .unwrap()
        .expect("request #2 arriving during drain must respawn daemon #2 and succeed");
    assert_eq!(r2.body, b"beta");
    let daemon2 = wait_for_ping(dir.path()).await;
    assert_ne!(daemon1.pid, daemon2.pid);

    let _ = daemon_stop(dir.path()).await;
}

#[tokio::test]
async fn stalled_cef_reader_does_not_block_second_client_from_acquiring_single_slot() {
    use pleb::transport::cef::CefRenderOptions;
    std::env::set_var("PLEB_NO_HOME_CEF", "1");
    let dir = TempStateDir::new();
    let cef_dir = dir.path().join("cef");
    std::fs::create_dir_all(&cef_dir).unwrap();
    let renderer_bin = cef_dir.join("pleb-renderer");
    let big_done_marker = dir.path().join("big-sent");
    let script = format!(
        r#"#!/usr/bin/env python3
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
# PLEB_RENDERER_POLICY=egress-v1
# PLEB_RENDERER_LIFECYCLE=lifecycle-v1
import json, sys, time
big_done = {big_done_marker:?}
sys.stdout.write(json.dumps({{
    "ready": True,
    "protocol": "v6-meta",
    "sandbox_capability": "sandbox-v1",
    "policy_revision": "egress-v1",
    "lifecycle_capability": "lifecycle-v1",
    "renderer_sandbox": {{"verified": True, "platform": {platform:?}, "detail": "mock"}},
    "error": None,
    "error_kind": None,
}}) + "\n")
sys.stdout.flush()
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        break
    req = json.loads(line)
    url = req["url"]
    if "big" in url:
        html = (b"<html><body>" + b"A" * (4 * 1024 * 1024) + b"</body></html>")
    else:
        time.sleep(0.05)
        html = b"<html><body>fast-slot-ok</body></html>"
    hdr = {{"status_code": 200, "final_url": url, "html_bytes": len(html), "meta_bytes": 0, "error": None}}
    sys.stdout.write(json.dumps(hdr) + "\n")
    sys.stdout.flush()
    sys.stdout.buffer.write(html)
    sys.stdout.buffer.flush()
    if "big" in url:
        with open(big_done, "w") as mf:
            mf.write("done\n")
"#,
        big_done_marker = big_done_marker,
        platform = pleb::transport::cef::expected_platform_sandbox(),
    );
    std::fs::write(&renderer_bin, script).unwrap();
    std::fs::set_permissions(&renderer_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let stderr_log = dir.path().join("daemon.stderr");
    let stderr_file = std::fs::File::create(&stderr_log).unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_pleb"))
        .args([
            "--state-dir",
            dir.path().to_str().unwrap(),
            "daemon",
            "run",
            "--daemon-idle-timeout",
            "30",
        ])
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_CEF_MAX_SLOTS", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file))
        .spawn()
        .unwrap();
    let mut ready = false;
    for _ in 0..200 {
        if let Some(status) = child.try_wait().unwrap() {
            let err = std::fs::read_to_string(&stderr_log).unwrap_or_default();
            panic!("daemon exited early ({status:?}): {err}");
        }
        if daemon_ping(dir.path()).await.is_some() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        ready,
        "timed out waiting for daemon ping at {}: {}",
        dir.path().display(),
        std::fs::read_to_string(&stderr_log).unwrap_or_default()
    );

    // Client #1 sends a 4 MiB CefRender request and reads 0 bytes.
    let mut stalled = tokio::net::UnixStream::connect(socket_path(dir.path()))
        .await
        .unwrap();
    let req1 = serde_json::json!({
        "op": "cef_render",
        "url": "https://mock.example/big",
        "wait_for_selector": null,
        "proxy": null,
        "timeout_ms": 10000,
        "reveal": "none",
        "scroll_steps": 0,
        "expected_protocol_version": PROTOCOL_VERSION,
        "expected_build_id": BUILD_ID,
    });
    stalled
        .write_all(format!("{req1}\n").as_bytes())
        .await
        .unwrap();
    stalled.flush().await.unwrap();
    // Wait until the mock renderer finishes emitting the 4 MiB payload and the
    // daemon begins writing it into client #1's unread Unix socket buffer.
    for _ in 0..200 {
        if big_done_marker.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        big_done_marker.exists(),
        "mock renderer never finished emitting /big: {}",
        std::fs::read_to_string(&stderr_log).unwrap_or_default()
    );
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Client #2 MUST immediately acquire the single CEF slot and finish while client #1 stays stalled.
    let started = Instant::now();
    let fast = tokio::time::timeout(
        Duration::from_secs(2),
        pleb::daemon::daemon_cef_render(
            dir.path(),
            None,
            Duration::from_secs(5),
            Duration::from_secs(30),
            false,
            "https://mock.example/fast",
            &CefRenderOptions::default(),
        ),
    )
    .await
    .expect("client #2 must not wait for stalled client #1 write")
    .unwrap();
    assert!(fast.html.contains("fast-slot-ok"));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "client #2 took {:?}",
        started.elapsed()
    );

    drop(stalled);
    let _ = daemon_stop(dir.path()).await;
    let _ = child.wait();
}
