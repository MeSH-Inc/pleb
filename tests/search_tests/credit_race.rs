//! Real entry points share a private state directory. The daemon fixture
//! captures and holds the first metered exchange without external traffic.
use super::{
    common, search_provider_statuses, EnvGuard, TempStateDir, DDG_FIXTURE, ENV_LOCK, EXA_OK,
};
use pleb::daemon::{socket_path, DaemonRequest, DaemonResponseHeader};
use pleb::search::{set_saved_policy, BudgetPolicy};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Child;

async fn start(dir: &Path, mcp: bool) -> Child {
    let cmd = common::PlebCmd::new(dir)
        .env_remove("PLEB_NO_DAEMON")
        .env("EXA_API_KEY", "fixture");
    let cmd = if mcp {
        cmd.arg("mcp")
    } else {
        cmd.args(["search", "cli one credit", "--provider", "auto", "--json"])
    };
    let mut child = cmd
        .into_tokio()
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if mcp {
        let init = common::jsonrpc_request(
            1,
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"credit-race","version":"1"}
            }),
        );
        let tool = common::mcp_tool_call(
            2,
            "pleb_search",
            json!({"query":"mcp one credit","provider":"federated"}),
        );
        stdin
            .write_all(format!("{init}\n{tool}\n").as_bytes())
            .await
            .unwrap();
    }
    child
}

async fn verify(child: Child, mcp: bool, expected: &str) {
    let out = child.wait_with_output().await.unwrap();
    let stdout = std::str::from_utf8(&out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result = if mcp {
        let mut replies = stdout
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        let response = replies.find(|r| r["id"] == 2).unwrap();
        response["result"]["structuredContent"].clone()
    } else {
        serde_json::from_str(stdout).unwrap()
    };
    assert_eq!(result["results"][0]["url"], expected, "{stdout}");
}

async fn request(listener: &UnixListener, child: &mut Child) -> (String, UnixStream) {
    loop {
        let (stream, _) = tokio::select! {
            res = listener.accept() => res.unwrap(),
            status = child.wait() => {
                let mut error = String::new();
                child.stderr.take().unwrap().read_to_string(&mut error).await.unwrap();
                child.stdout.take().unwrap().read_to_string(&mut error).await.unwrap();
                panic!("search exited before dispatch ({status:?}) {error}");
            }
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap() == 0 {
            continue;
        }
        let mut header = DaemonResponseHeader::ok_empty();
        match serde_json::from_str::<DaemonRequest>(&line).unwrap() {
            DaemonRequest::SearchHttp {
                url, body_bytes, ..
            } => {
                let mut buf = vec![0; body_bytes];
                reader.read_exact(&mut buf).await.unwrap();
                return (url, reader.into_inner());
            }
            DaemonRequest::HttpGet { url, .. } => return (url, reader.into_inner()),
            DaemonRequest::Ping => {
                header.body_bytes = 0;
                let bytes = format!("{}\n", serde_json::to_string(&header).unwrap());
                reader.get_mut().write_all(bytes.as_bytes()).await.unwrap();
            }
            other => panic!("unexpected daemon request {other:?}"),
        }
    }
}

async fn reply(mut stream: UnixStream, content_type: &str, body: &str, final_url: Option<String>) {
    let mut header = DaemonResponseHeader::ok_empty();
    header.status_code = Some(200);
    header.final_url = final_url;
    header.content_type = Some(content_type.to_owned());
    header.body_bytes = body.len();
    let bytes = format!("{}\n{body}", serde_json::to_string(&header).unwrap());
    stream.write_all(bytes.as_bytes()).await.unwrap();
}

async fn race(policy: BudgetPolicy, mcp_first: bool) {
    let state = TempStateDir::new();
    let dir = state.path();
    let grant = common::PlebCmd::new(dir)
        .args(["auth", "budget", "exa", "--once", "1", "--free"])
        .output_async()
        .await;
    assert!(grant.status.success());
    set_saved_policy(dir, policy).unwrap();
    let view = || {
        let budget = search_provider_statuses(dir).unwrap()["exa"]
            .budget
            .clone()
            .unwrap();
        (budget.remaining, budget.spent, budget.reserved)
    };
    let listener = UnixListener::bind(socket_path(dir)).unwrap();
    let mut first = start(dir, mcp_first).await;
    let (metered, hold) = request(&listener, &mut first).await;
    assert_eq!(metered, "https://api.exa.ai/search");
    assert_eq!(view(), (Some(0), 0, 1));
    let mut second = start(dir, !mcp_first).await;
    let (fallback, stream) = request(&listener, &mut second).await;
    assert!(
        fallback.starts_with("https://html.duckduckgo.com/html/"),
        "{fallback}"
    );
    reply(stream, "text/html", DDG_FIXTURE, Some(fallback)).await;
    verify(second, !mcp_first, "https://rust-lang.org/").await;
    assert_eq!(view(), (Some(0), 0, 1));
    reply(hold, "application/json", EXA_OK, None).await;
    verify(first, mcp_first, "https://exa.example").await;
    assert_eq!(view(), (Some(0), 1, 0));
}

#[tokio::test]
async fn cli_and_mcp_each_win_and_honor_the_others_pending_credit() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::new(&[("EXA_API_KEY", "fixture")]);
    for policy in [BudgetPolicy::Balanced, BudgetPolicy::FreeOnly] {
        for mcp_first in [false, true] {
            tokio::time::timeout(Duration::from_secs(12), race(policy, mcp_first))
                .await
                .unwrap_or_else(|_| panic!("timeout for {policy:?}, mcp first={mcp_first}"));
        }
    }
}
