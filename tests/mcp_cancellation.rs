#![cfg(unix)]

mod common;

use common::{initialize_request, send_rpc, TempStateDir};
use pleb::context::{McpProfile, RuntimeConfig, RuntimeContext};
use pleb::mcp::serve_io;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(5);

struct Session {
    input: DuplexStream,
    output: BufReader<DuplexStream>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Session {
    fn new(state: &TempStateDir, daemon: bool, profile: McpProfile) -> Self {
        let ctx = RuntimeContext::new(RuntimeConfig {
            state_dir: state.path().to_owned(),
            use_daemon: daemon,
            allow_local_mcp_batch_for_tests: true,
            daemon_executable: Some(env!("CARGO_BIN_EXE_pleb").into()),
            daemon_idle_timeout: Duration::from_secs(15),
            no_web_bot_auth: true,
            mcp_profile: profile,
            timeout: Duration::from_secs(30),
            ..Default::default()
        })
        .unwrap();
        let (input, requests) = tokio::io::duplex(8192);
        let (replies, output) = tokio::io::duplex(128);
        let task = tokio::spawn(serve_io(Arc::new(ctx), BufReader::new(requests), replies));
        Self {
            input,
            output: BufReader::new(output),
            task,
        }
    }

    async fn send(&mut self, request: Value) {
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn receive(&mut self, id: Value) -> Value {
        let response = self.read_reply().await;
        assert_eq!(response["id"], id, "{response}");
        response
    }

    async fn read_reply(&mut self) -> Value {
        let mut line = String::new();
        timeout(LIMIT, self.output.read_line(&mut line))
            .await
            .unwrap_or_else(|_| panic!("waiting for a reply"))
            .unwrap();
        assert!(line.ends_with('\n'));
        serde_json::from_str(&line).unwrap()
    }

    async fn finish(mut self) {
        self.input.shutdown().await.unwrap();
        let mut rest = String::new();
        timeout(LIMIT, self.output.read_to_string(&mut rest))
            .await
            .unwrap()
            .unwrap();
        assert!(rest.is_empty(), "late reply: {rest}");
        self.task.await.unwrap().unwrap();
    }
}

fn ping(id: u64) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"ping"})
}

fn cancel(id: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}})
}

fn fetch(origin: &TcpListener, id: Value, path: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
        "name":"pleb_fetch","arguments":{"url":format!("http://{}{path}",origin.local_addr().unwrap())}
    }})
}

async fn accept(origin: &TcpListener, path: &str) -> TcpStream {
    timeout(LIMIT, async {
        let (socket, _) = origin.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
        }
        let requested = headers.split_ascii_whitespace().nth(1).unwrap();
        assert_eq!(requested.split('?').next().unwrap(), path);
        reader.into_inner()
    })
    .await
    .expect("origin request")
}

async fn answer(socket: TcpStream) {
    serve_body(socket, "text/plain", "fresh page").await;
}

async fn serve_body(mut socket: TcpStream, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

async fn disconnected(mut socket: TcpStream) {
    match timeout(LIMIT, socket.read_u8())
        .await
        .expect("cancel must close the origin request")
    {
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
            ) => {}
        other => panic!("expected closed socket, got {other:?}"),
    }
}

#[tokio::test]
async fn cancel_held_fetch_keeps_session_usable_and_drains_the_transport() {
    for daemon in [false, true] {
        let state = TempStateDir::new();
        for profile in [McpProfile::Core, McpProfile::Full] {
            for protocol in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
                let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut s = Session::new(&state, daemon, profile);
                s.send(initialize_request(1, protocol)).await;
                assert_eq!(
                    s.receive(json!(1)).await["result"]["protocolVersion"],
                    protocol
                );
                s.send(fetch(&origin, json!(2), "/held")).await;
                let held = accept(&origin, "/held").await;
                s.send(cancel(json!("2"))).await;
                s.send(cancel(json!(99))).await;
                let mut malformed = cancel(json!(2));
                malformed["params"]["reason"] = json!(42);
                s.send(malformed).await;
                s.send(ping(3)).await;
                assert_eq!(s.receive(json!(3)).await["result"], json!({}));
                assert_eq!(
                    held.try_read(&mut [0]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                s.send(fetch(&origin, json!("2"), "/never")).await;
                s.send(cancel(json!("2"))).await;
                s.send(cancel(json!(2))).await;
                s.send(cancel(json!(2))).await;
                s.send(ping(4)).await;
                assert_eq!(s.receive(json!(4)).await["result"], json!({}));
                disconnected(held).await;
                if daemon {
                    timeout(LIMIT, async {
                        while pleb::daemon::daemon_ping(state.path())
                            .await
                            .unwrap()
                            .active_requests
                            != 0
                        {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("daemon drained");
                }
                s.send(fetch(&origin, json!(2), "/next")).await;
                answer(accept(&origin, "/next").await).await;
                let response = s.receive(json!(2)).await;
                assert_eq!(response["result"]["isError"], false, "{response}");
                assert_eq!(
                    response["result"].get("structuredContent").is_some(),
                    protocol >= "2025-06-18"
                );
                s.send(cancel(json!(2))).await;
                s.finish().await;
            }
        }
        if daemon {
            assert!(pleb::daemon::daemon_stop(state.path()).await.unwrap());
        }
    }
}

#[tokio::test]
async fn partial_frame_survives_completion_and_eof_drains_accepted_work() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    s.send(fetch(&origin, json!("first"), "/first")).await;
    let first = accept(&origin, "/first").await;
    s.send(fetch(&origin, json!("next"), "/next")).await;
    s.send(ping(1)).await;
    s.receive(json!(1)).await;
    let line = format!("{}\n", ping(2));
    s.input.write_all(&line.as_bytes()[..10]).await.unwrap();
    answer(first).await;
    s.receive(json!("first")).await;
    let next = accept(&origin, "/next").await;
    s.input.write_all(&line.as_bytes()[10..]).await.unwrap();
    s.input.shutdown().await.unwrap();
    s.receive(json!(2)).await;
    answer(next).await;
    s.receive(json!("next")).await;
    s.finish().await;
}

#[tokio::test]
async fn control_messages_survive_saturated_queue_and_slow_output() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    // This line cannot fit in the 128-byte reply pipe until we read it.
    s.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .await;
    s.send(fetch(&origin, json!("active"), "/active")).await;
    let active = accept(&origin, "/active").await;
    for id in 2..=34 {
        s.send(fetch(&origin, json!(id), "/queued")).await;
    }
    s.send(cancel(json!(2))).await;
    s.send(ping(35)).await;
    s.send(fetch(&origin, json!(36), "/queued")).await;
    for id in 3..=33 {
        s.send(cancel(json!(id))).await;
    }
    s.send(cancel(json!(36))).await;
    s.send(cancel(json!("active"))).await;
    disconnected(active).await;
    assert_eq!(
        s.receive(json!(1)).await["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    assert_eq!(s.receive(json!(34)).await["error"]["code"], -32000);
    s.receive(json!(35)).await;
    s.send(ping(37)).await;
    s.receive(json!(37)).await;
    s.finish().await;
}

fn mcp_command(state: &TempStateDir) -> tokio::process::Command {
    use std::process::Stdio;
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_pleb"));
    command
        .env_clear()
        .env("HOME", state.path())
        .env("PLEB_HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .args(["mcp", "--no-daemon"])
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[tokio::test]
async fn broken_stdout_terminates_mcp_even_with_stdin_open() {
    let state = TempStateDir::new();
    let mut child = mcp_command(&state).spawn().unwrap();
    drop(child.stdout.take());
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(format!("{}\n", ping(1)).as_bytes())
        .await
        .unwrap();
    let status = timeout(LIMIT, child.wait())
        .await
        .expect("stdout failure must not wait for stdin EOF")
        .unwrap();
    assert!(!status.success());
    drop(input);
}

#[tokio::test]
async fn cancellation_is_local_to_one_session_even_when_ids_match() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut a = Session::new(&state, true, McpProfile::Full);
    let mut b = Session::new(&state, true, McpProfile::Core);
    a.send(fetch(&origin, json!("job"), "/one")).await;
    let one = accept(&origin, "/one").await;
    b.send(fetch(&origin, json!("job"), "/two")).await;
    let two = accept(&origin, "/two").await;
    a.send(cancel(json!("job"))).await;
    disconnected(one).await;
    answer(two).await;
    assert_eq!(b.receive(json!("job")).await["result"]["isError"], false);
    a.finish().await;
    b.finish().await;
    assert!(pleb::daemon::daemon_stop(state.path()).await.unwrap());
}

#[tokio::test]
async fn cancelling_search_preserves_only_the_dispatched_reservation() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut child = mcp_command(&state)
        .env(
            "SEARXNG_URL",
            format!("http://{}", origin.local_addr().unwrap()),
        )
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let search = |id| {
        json!({"jsonrpc":"2.0","method":"tools/call","id":id,"params":{
            "name":"pleb_search","arguments":{"provider":"searxng","query":"timetables"}
        }})
    };
    input
        .write_all(format!("{}\n", search(1)).as_bytes())
        .await
        .unwrap();
    let socket = accept(&origin, "/search").await;
    for message in [search(2), cancel(json!(2)), cancel(json!(1))] {
        input
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }
    let pong = timeout(LIMIT, send_rpc(&mut input, &mut output, &ping(3)))
        .await
        .unwrap();
    assert_eq!(pong["id"], 3, "{pong}");
    disconnected(socket).await;
    drop(input);
    assert!(timeout(LIMIT, child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    let health: Value =
        serde_json::from_slice(&std::fs::read(state.path().join("search-state.json")).unwrap())
            .unwrap();
    assert_eq!(health["searxng"]["month_requests"], 1, "{health}");
}

#[tokio::test]
async fn queued_wire_bytes_are_bounded_and_reclaimed_on_cancel() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    s.send(fetch(&origin, json!(1), "/held")).await;
    let socket = accept(&origin, "/held").await;
    let padding = vec![b' '; 3 * 1024 * 1024];
    for id in 2..=5 {
        s.input.write_all(&padding).await.unwrap();
        s.send(fetch(&origin, json!(id), "/queued")).await;
        if id == 4 {
            assert_eq!(s.receive(json!(4)).await["error"]["code"], -32000);
            s.send(cancel(json!(2))).await;
        }
    }
    for id in [3, 5, 1] {
        s.send(cancel(json!(id))).await;
    }
    disconnected(socket).await;
    s.finish().await;
}

#[tokio::test]
async fn batch_cancel_drops_all_active_workers_and_never_dispatches_the_tail() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    let base = format!("http://{}", origin.local_addr().unwrap());
    let urls: Vec<_> = (0..10).map(|n| format!("{base}/batch?item={n}")).collect();
    s.send(
        json!({"jsonrpc":"2.0","method":"tools/call","id":1,"params":{
            "name":"pleb_fetch","arguments":{"urls":urls}
        }}),
    )
    .await;
    let mut sockets = vec![];
    // Two host permits are active, two workers await permits, six items remain.
    for _ in 0..2 {
        sockets.push(accept(&origin, "/batch").await);
    }
    s.send(cancel(json!(1))).await;
    for socket in sockets {
        disconnected(socket).await;
    }
    // Another batch acquisition would arrive ahead of the next serial call.
    s.send(fetch(&origin, json!(2), "/after")).await;
    answer(accept(&origin, "/after").await).await;
    assert_eq!(s.receive(json!(2)).await["result"]["isError"], false);
    s.finish().await;
}

#[tokio::test]
async fn racing_cancel_and_completion_have_at_most_one_result_before_the_barrier() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Core);
    for n in 0..5 {
        let path = format!("/race{n}");
        s.send(fetch(&origin, json!(1), &path)).await;
        answer(accept(&origin, &path).await).await;
        s.send(cancel(json!(1))).await;
        s.send(json!({"jsonrpc":"2.0","method":"tools/list","id":2}))
            .await;
        let mut reply = s.read_reply().await;
        if reply["id"] == 1 {
            assert_eq!(reply["result"]["isError"], false);
            reply = s.read_reply().await;
        }
        assert_eq!(reply["id"], 2);
        assert!(reply["result"]["tools"].is_array());
    }
    s.finish().await;
}

#[tokio::test]
async fn cancelling_crawl_drops_the_child_request_and_remaining_frontier() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    let base = format!("http://{}", origin.local_addr().unwrap());
    s.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"pleb_crawl","arguments":{"url":format!("{base}/seed"),"depth":1,"max_pages":10,"robots":"ignore"}
    }})).await;
    let seed = accept(&origin, "/seed").await;
    let links = (0..9)
        .map(|i| format!(r#"<a href="/child?item={i}">Page {i}</a>"#))
        .collect::<String>();
    let body = format!("<html><body><main><h1>Contents</h1>{links}</main></body></html>");
    serve_body(seed, "text/html", &body).await;
    let child = accept(&origin, "/child").await;
    s.send(cancel(json!(1))).await;
    disconnected(child).await;
    s.send(fetch(&origin, json!(2), "/after")).await;
    answer(accept(&origin, "/after").await).await;
    assert_eq!(s.receive(json!(2)).await["result"]["isError"], false);
    s.finish().await;
}

#[tokio::test]
async fn cancelling_a_held_cef_render_reaps_the_owned_process() {
    use std::os::unix::fs::PermissionsExt;
    let state = TempStateDir::new();
    let renderer = state.path().join("cef/pleb-renderer");
    let marker = state.path().join("rendering");
    std::fs::create_dir(renderer.parent().unwrap()).unwrap();
    let ready = json!({"ready":true,"protocol":"v6-meta","sandbox_capability":"sandbox-v1",
        "renderer_sandbox":{"verified":true,"platform":pleb::transport::cef::expected_platform_sandbox(),"detail":"mock"}});
    let script = format!(
        r#"#!/bin/sh
# PLEB_RENDERER_PROTOCOL=v6-meta
# PLEB_RENDERER_SANDBOX=sandbox-v1
echo '{ready}'
read -r request
echo $$ > '{marker}'
exec sleep 30
"#,
        marker = marker.display()
    );
    std::fs::write(&renderer, script).unwrap();
    std::fs::set_permissions(&renderer, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    s.send(
        json!({"jsonrpc":"2.0","id":"render","method":"tools/call","params":{
            "name":"pleb_fetch","arguments":{"url":"https://mock.example/held","render":"cef"}
        }}),
    )
    .await;
    let pid = timeout(LIMIT, async {
        loop {
            if let Some(pid) = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("render started");
    s.send(cancel(json!("render"))).await;
    s.send(ping(2)).await;
    s.receive(json!(2)).await;
    // Signal 0 only probes existence. A zombie would still be visible.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    s.finish().await;
}
