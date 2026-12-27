#![cfg(unix)]

use crate::common::{
    http_response, initialize_request, jsonrpc_notification, jsonrpc_request, mcp_tool_call,
    send_rpc, write_mock_cef_renderer, TempStateDir,
};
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
    jsonrpc_request(id, "ping", json!({}))
}

fn cancel(id: Value) -> Value {
    jsonrpc_notification("notifications/cancelled", json!({"requestId": id}))
}

fn fetch(origin: &TcpListener, id: Value, path: &str) -> Value {
    mcp_tool_call(
        id,
        "pleb_fetch",
        json!({"url": format!("http://{}{path}", origin.local_addr().unwrap())}),
    )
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
    socket
        .write_all(&http_response("200 OK", content_type, &[], body.as_bytes()))
        .await
        .unwrap();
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
                let never = accept(&origin, "/never").await;
                s.send(cancel(json!("2"))).await;
                disconnected(never).await;
                assert_eq!(
                    held.try_read(&mut [0]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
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
                // Newer protocols put the metadata and the page in separate text blocks.
                let blocks = response["result"]["content"].as_array().unwrap().len();
                assert_eq!(blocks, if protocol >= "2025-06-18" { 2 } else { 1 });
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
    let next = accept(&origin, "/next").await;
    s.send(ping(1)).await;
    s.receive(json!(1)).await;
    let line = format!("{}\n", ping(2));
    s.input.write_all(&line.as_bytes()[..10]).await.unwrap();
    answer(first).await;
    s.input.write_all(&line.as_bytes()[10..]).await.unwrap();
    s.input.shutdown().await.unwrap();
    answer(next).await;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..3 {
        let reply = s.read_reply().await;
        seen.insert(reply["id"].clone());
    }
    assert!(seen.contains(&json!("first")));
    assert!(seen.contains(&json!("next")));
    assert!(seen.contains(&json!(2)));
    s.finish().await;
}

#[tokio::test]
async fn control_messages_survive_saturated_queue_and_slow_output() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    // This line cannot fit in the 128-byte reply pipe until we read it.
    s.send(jsonrpc_request(1, "tools/list", json!({}))).await;
    // Occupy all 4 concurrent active call slots (distinct origins so per-origin cap of 2 does not block).
    let origin2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    s.send(fetch(&origin, json!("active"), "/active")).await;
    let active = accept(&origin, "/active").await;
    s.send(fetch(&origin, json!(2), "/active2")).await;
    let active2 = accept(&origin, "/active2").await;
    s.send(fetch(&origin2, json!(3), "/active3")).await;
    let active3 = accept(&origin2, "/active3").await;
    s.send(fetch(&origin2, json!(4), "/active4")).await;
    let active4 = accept(&origin2, "/active4").await;
    // Fill MAX_PENDING (32) queued requests (5..=36), then overflow on 37.
    for id in 5..=37 {
        s.send(fetch(&origin, json!(id), "/queued")).await;
    }
    s.send(cancel(json!(5))).await;
    s.send(ping(38)).await;
    s.send(fetch(&origin, json!(39), "/queued")).await;
    for id in 6..=36 {
        s.send(cancel(json!(id))).await;
    }
    s.send(cancel(json!(39))).await;
    for id in [json!("active"), json!(2), json!(3), json!(4)] {
        s.send(cancel(id)).await;
    }
    for sock in [active, active2, active3, active4] {
        disconnected(sock).await;
    }
    let mut got = std::collections::HashMap::new();
    for _ in 0..3 {
        let reply = s.read_reply().await;
        got.insert(reply["id"].clone(), reply);
    }
    assert_eq!(
        got[&json!(1)]["result"]["tools"].as_array().unwrap().len(),
        7
    );
    assert_eq!(got[&json!(37)]["error"]["code"], -32000);
    assert_eq!(got[&json!(38)]["result"], json!({}));
    s.send(ping(40)).await;
    s.receive(json!(40)).await;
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
    // A child another test is starting can hold the read end for a moment, so
    // the first reply may still find a reader. Later replies cannot.
    let status = timeout(LIMIT, async {
        for id in 1.. {
            let _ = input.write_all(format!("{}\n", ping(id)).as_bytes()).await;
            if let Ok(status) = timeout(Duration::from_millis(200), child.wait()).await {
                return status.unwrap();
            }
        }
        unreachable!()
    })
    .await
    .expect("stdout failure must not wait for stdin EOF");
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
    let hold_origin_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hold_origin_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut child = mcp_command(&state)
        .env(
            "SEARXNG_URL",
            format!("http://{}", origin.local_addr().unwrap()),
        )
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let search = |id: u64| {
        mcp_tool_call(
            id,
            "pleb_search",
            json!({"provider": "searxng", "query": "timetables"}),
        )
    };
    input
        .write_all(format!("{}\n", search(1)).as_bytes())
        .await
        .unwrap();
    let socket = accept(&origin, "/search").await;
    // Occupy the remaining 3 active call slots so `search(2)` is queued behind active work.
    let mut held = Vec::new();
    for (id, listener, path) in [
        (10, &hold_origin_a, "/h1"),
        (11, &hold_origin_a, "/h2"),
        (12, &hold_origin_b, "/h3"),
    ] {
        input
            .write_all(format!("{}\n", fetch(listener, json!(id), path)).as_bytes())
            .await
            .unwrap();
        held.push(accept(listener, path).await);
    }
    for message in [
        search(2),
        cancel(json!(2)),
        cancel(json!(1)),
        cancel(json!(10)),
        cancel(json!(11)),
        cancel(json!(12)),
    ] {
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
    for s in held {
        disconnected(s).await;
    }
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
    let origin2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    // Fill all 4 active slots before testing queued byte accounting.
    let mut held = Vec::new();
    for (id, listener, path) in [
        (1, &origin, "/held1"),
        (10, &origin, "/held2"),
        (11, &origin2, "/held3"),
        (12, &origin2, "/held4"),
    ] {
        s.send(fetch(listener, json!(id), path)).await;
        held.push(accept(listener, path).await);
    }
    let padding = vec![b' '; 3 * 1024 * 1024];
    for id in 2..=5 {
        s.input.write_all(&padding).await.unwrap();
        s.send(fetch(&origin, json!(id), "/queued")).await;
        if id == 4 {
            assert_eq!(s.receive(json!(4)).await["error"]["code"], -32000);
            s.send(cancel(json!(2))).await;
        }
    }
    for id in [3, 5, 1, 10, 11, 12] {
        s.send(cancel(json!(id))).await;
    }
    for socket in held {
        disconnected(socket).await;
    }
    s.finish().await;
}

#[tokio::test]
async fn batch_cancel_drops_all_active_workers_and_never_dispatches_the_tail() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    let base = format!("http://{}", origin.local_addr().unwrap());
    let urls: Vec<_> = (0..10).map(|n| format!("{base}/batch?item={n}")).collect();
    s.send(mcp_tool_call(1, "pleb_fetch", json!({"urls": urls})))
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
async fn racing_cancel_and_completion_have_at_most_one_result_per_id() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Core);
    let mut fetch_counts = std::collections::HashMap::<i64, usize>::new();
    let mut list_seen = std::collections::HashSet::<i64>::new();
    let mut ping_seen = std::collections::HashSet::<i64>::new();
    for n in 0..5i64 {
        let fetch_id = 10 + n;
        let list_id = 100 + n;
        let ping_id = 200 + n;
        let path = format!("/race{n}");
        s.send(fetch(&origin, json!(fetch_id), &path)).await;
        answer(accept(&origin, &path).await).await;
        s.send(cancel(json!(fetch_id))).await;
        s.send(jsonrpc_request(list_id, "tools/list", json!({})))
            .await;
        s.send(ping(ping_id as u64)).await;
        while !list_seen.contains(&list_id) || !ping_seen.contains(&ping_id) {
            let reply = s.read_reply().await;
            let id = reply["id"].as_i64().unwrap();
            if id == fetch_id {
                assert_eq!(reply["result"]["isError"], false, "{reply}");
                *fetch_counts.entry(id).or_default() += 1;
                assert!(fetch_counts[&id] <= 1, "duplicate reply for {id}");
            } else if id == list_id {
                assert!(reply["result"]["tools"].is_array());
                assert!(list_seen.insert(id));
            } else if id == ping_id {
                assert!(ping_seen.insert(id));
            } else if (10..15).contains(&id) {
                assert_eq!(reply["result"]["isError"], false, "{reply}");
                *fetch_counts.entry(id).or_default() += 1;
                assert!(fetch_counts[&id] <= 1, "duplicate reply for {id}");
            } else {
                panic!("unexpected reply: {reply}");
            }
        }
    }
    s.input.shutdown().await.unwrap();
    loop {
        let mut line = String::new();
        let n = timeout(LIMIT, s.output.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        if n == 0 {
            break;
        }
        let reply: Value = serde_json::from_str(&line).unwrap();
        let id = reply["id"].as_i64().unwrap();
        assert!((10..15).contains(&id), "unexpected late reply: {reply}");
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        *fetch_counts.entry(id).or_default() += 1;
        assert!(fetch_counts[&id] <= 1, "duplicate reply for {id}");
    }
    s.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancelling_crawl_drops_the_child_request_and_remaining_frontier() {
    let state = TempStateDir::new();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = Session::new(&state, false, McpProfile::Full);
    let base = format!("http://{}", origin.local_addr().unwrap());
    s.send(mcp_tool_call(
        1,
        "pleb_crawl",
        json!({"url": format!("{base}/seed"), "depth": 1, "max_pages": 10, "robots": "ignore"}),
    ))
    .await;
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
    let state = TempStateDir::new();
    let marker = state.path().join("rendering");
    write_mock_cef_renderer(
        state.path(),
        "import os, time",
        Some(&format!(
            "open({:?}, 'w').write(str(os.getpid()))\ntime.sleep(30)",
            marker.to_str().unwrap()
        )),
    );
    let mut s = Session::new(&state, false, McpProfile::Full);
    s.send(mcp_tool_call(
        "render",
        "pleb_fetch",
        json!({"url": "https://mock.example/held", "render": "cef"}),
    ))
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

#[tokio::test]
async fn invalid_envelopes_cannot_start_or_cancel_work_and_notifications_stay_silent() {
    for profile in [McpProfile::Core, McpProfile::Full] {
        let state = TempStateDir::new();
        let mut session = Session::new(&state, false, profile);
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        for id in [
            json!(true),
            json!(null),
            json!(0.1),
            json!(2.0),
            json!([]),
            json!({}),
            json!("x".repeat(1023)),
        ] {
            session.send(fetch(&origin, id.clone(), "/invalid")).await;
            assert_eq!(session.receive(Value::Null).await["error"]["code"], -32600);
            session.send(cancel(id)).await;
        }
        for version in [json!("1.0"), json!(2), Value::Null] {
            let mut bad = ping(90);
            bad["jsonrpc"] = version;
            session.send(bad).await;
            assert_eq!(session.receive(json!(90)).await["error"]["code"], -32600);
        }
        session.send(json!({"id":90,"method":"ping"})).await;
        assert_eq!(session.receive(json!(90)).await["error"]["code"], -32600);
        session.send(json!({"method":"ping"})).await;
        session
            .send(json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"pleb_status"}}))
            .await;
        session.send(fetch(&origin, json!(-1), "/valid")).await;
        let held = accept(&origin, "/valid").await;
        session.send(json!({"jsonrpc":"2.1","method":"notifications/cancelled","params":{"requestId":-1}})).await;
        session.send(cancel(json!("-1"))).await;
        session.send(cancel(json!(-1.0))).await;
        session.send(ping(91)).await;
        assert_eq!(session.receive(json!(91)).await["result"], json!({}));
        assert_eq!(
            held.try_read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        session.send(cancel(json!(-1))).await;
        disconnected(held).await;
        session.finish().await;
    }
}
