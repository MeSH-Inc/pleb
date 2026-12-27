use crate::common::{
    jsonrpc_notification, mcp_tool_call, test_runtime_config, MockHttpResponse, MockHttpServer,
    PlebCmd, TempStateDir,
};

use pleb::auth::{set_credential, CredentialProvider, CredentialStorage};
use pleb::context::RuntimeContext;
use pleb::fetch::{fetch_target, FetchError, FetchOptions, FetchTarget};
use pleb::policy::{BlockReason, RenderMode, ResourcePolicy};
use pleb::transport::cdp::ws::{accept_server_with_headers, WsMessage as Message};
use pleb::transport::cdp::{
    sanitize_cdp_url_for_display, validate_cdp_url, validate_loopback_page_cdp_url,
    CdpRenderOptions, CdpRenderer, MAX_UNSOLICITED_EVENTS,
};
use pleb::transport::{transport_error_kind, ResponseTooLargeError, TransportErrorKind};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct RecordedRpc {
    method: String,
    session_id: Option<String>,
    params: Value,
}

#[derive(Default)]
struct ServerLog {
    request_uris: Vec<String>,
    request_headers: Vec<HashMap<String, String>>,
    rpcs: Vec<RecordedRpc>,
    received_close_frame: bool,
}

type RpcHandler = Arc<
    dyn Fn(i64, &str, &Option<String>, &Value, Arc<Mutex<ServerLog>>) -> Vec<Message> + Send + Sync,
>;

async fn wait_for_close_frame(log: &Arc<Mutex<ServerLog>>) {
    for _ in 0..50 {
        if log.lock().unwrap().received_close_frame {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn spawn_mock_cdp_server(handler: RpcHandler) -> (String, u16, Arc<Mutex<ServerLog>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(ServerLog::default()));
    let log_bg = Arc::clone(&log);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            let log_conn = Arc::clone(&log_bg);
            tokio::spawn(async move {
                let log_hdr = Arc::clone(&log_conn);
                let on_headers = |uri: &str, headers: &HashMap<String, String>| {
                    let mut guard = log_hdr.lock().unwrap();
                    guard.request_uris.push(uri.to_string());
                    guard.request_headers.push(headers.clone());
                    Ok(())
                };
                let Ok(mut ws) = accept_server_with_headers(stream, on_headers).await else {
                    return;
                };
                while let Ok(Some(msg)) = ws.recv().await {
                    match msg {
                        Message::Text(text) => {
                            let Ok(val) = serde_json::from_str::<Value>(text.as_str()) else {
                                continue;
                            };
                            let id = val["id"].as_i64().unwrap_or(0);
                            let method = val["method"].as_str().unwrap_or("").to_string();
                            let session_id = val["sessionId"].as_str().map(str::to_string);
                            let params = val["params"].clone();
                            log_conn.lock().unwrap().rpcs.push(RecordedRpc {
                                method: method.clone(),
                                session_id: session_id.clone(),
                                params: params.clone(),
                            });
                            for reply in
                                handler(id, &method, &session_id, &params, Arc::clone(&log_conn))
                            {
                                if ws.send(reply).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Message::Close => {
                            log_conn.lock().unwrap().received_close_frame = true;
                            let _ = ws.send(Message::Close).await;
                            break;
                        }
                        Message::Ping(payload) => {
                            let _ = ws.send(Message::Pong(payload)).await;
                        }
                        _ => {}
                    }
                }
            });
        }
    });

    (format!("ws://127.0.0.1:{port}"), port, log)
}

fn json_msg(val: Value) -> Message {
    Message::Text(val.to_string())
}

fn rpc_ok(id: i64, session_id: &Option<String>, result: Value) -> Message {
    let mut obj = json!({ "id": id, "result": result });
    if let Some(sid) = session_id {
        obj["sessionId"] = json!(sid);
    }
    json_msg(obj)
}

fn rpc_err(id: i64, session_id: &Option<String>, code: i64, message: &str) -> Message {
    let mut obj = json!({ "id": id, "error": { "code": code, "message": message } });
    if let Some(sid) = session_id {
        obj["sessionId"] = json!(sid);
    }
    json_msg(obj)
}

fn rpc_event(session_id: Option<&str>, method: &str, params: Value) -> Message {
    let mut obj = json!({ "method": method, "params": params });
    if let Some(sid) = session_id {
        obj["sessionId"] = json!(sid);
    }
    json_msg(obj)
}

fn method_not_found(id: i64, sid: &Option<String>) -> Vec<Message> {
    vec![rpc_err(id, sid, -32601, "Method not found")]
}

fn frame_tree_reply(id: i64, sid: &Option<String>, frame: Value) -> Vec<Message> {
    vec![rpc_ok(id, sid, json!({ "frameTree": { "frame": frame } }))]
}

fn doc_response_event(
    sid: Option<&str>,
    req_id: &str,
    frame_id: &str,
    url: &str,
    status: u16,
    mime: &str,
    headers: Value,
) -> Message {
    rpc_event(
        sid,
        "Network.responseReceived",
        json!({
            "requestId": req_id,
            "frameId": frame_id,
            "type": "Document",
            "response": { "url": url, "status": status, "mimeType": mime, "headers": headers }
        }),
    )
}

fn nav_ok(
    id: i64,
    sid: &Option<String>,
    frame_id: &str,
    req_id: &str,
    url: &str,
    status: u16,
) -> Vec<Message> {
    let s = sid.as_deref();
    vec![
        doc_response_event(
            s,
            req_id,
            frame_id,
            url,
            status,
            "text/html",
            json!({ "Content-Type": "text/html" }),
        ),
        rpc_ok(id, sid, json!({ "frameId": frame_id, "loaderId": req_id })),
        rpc_event(s, "Page.loadEventFired", json!({ "timestamp": 1.0 })),
    ]
}

fn xhr_events(
    sid: Option<&str>,
    req_id: &str,
    res_type: &str,
    url: &str,
    method: &str,
    mime: &str,
    len: &str,
) -> [Message; 2] {
    [
        rpc_event(
            sid,
            "Network.requestWillBeSent",
            json!({ "requestId": req_id, "frameId": "main-frame", "type": res_type, "request": { "url": url, "method": method } }),
        ),
        rpc_event(
            sid,
            "Network.responseReceived",
            json!({ "requestId": req_id, "frameId": "main-frame", "type": res_type, "response": { "url": url, "status": 200, "mimeType": mime, "headers": { "Content-Length": len } } }),
        ),
    ]
}

fn default_browser_rpc(
    id: i64,
    method: &str,
    sid: &Option<String>,
    tgt: &str,
    sess: &str,
    frame_id: &str,
) -> Option<Vec<Message>> {
    match method {
        "Target.createTarget" => Some(vec![rpc_ok(id, sid, json!({ "targetId": tgt }))]),
        "Target.attachToTarget" => Some(vec![rpc_ok(id, sid, json!({ "sessionId": sess }))]),
        "Target.closeTarget" => Some(vec![rpc_ok(id, sid, json!({ "success": true }))]),
        "Page.enable"
        | "Network.enable"
        | "Fetch.enable"
        | "Fetch.continueRequest"
        | "Fetch.failRequest" => Some(vec![rpc_ok(id, sid, json!({}))]),
        "Page.getFrameTree" => Some(frame_tree_reply(id, sid, json!({ "id": frame_id }))),
        "Kitesurf.getPageState" => Some(vec![rpc_ok(id, sid, json!({ "seq": 1 }))]),
        "DOM.getDocument" => Some(vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 1 } }))]),
        _ => None,
    }
}

fn auth_ctx_reply(id: i64, method: &str, sid: &Option<String>, n: u8) -> Option<Vec<Message>> {
    let (ctx_id, tgt_id, sess_id) = (
        format!("ctx-ephemeral-{n}"),
        format!("tgt-{n}"),
        format!("sess-{n}"),
    );
    match method {
        "Target.createBrowserContext" => {
            Some(vec![rpc_ok(id, sid, json!({ "browserContextId": ctx_id }))])
        }
        "Target.createTarget" => Some(vec![rpc_ok(id, sid, json!({ "targetId": tgt_id }))]),
        "Target.getTargetInfo" => Some(vec![rpc_ok(
            id,
            sid,
            json!({ "targetInfo": { "targetId": tgt_id, "browserContextId": ctx_id } }),
        )]),
        "Target.attachToTarget" => Some(vec![rpc_ok(id, sid, json!({ "sessionId": sess_id }))]),
        "Page.getFrameTree" => Some(frame_tree_reply(id, sid, json!({ "id": "main-frame" }))),
        "Page.addScriptToEvaluateOnNewDocument" => Some(vec![rpc_ok(
            id,
            sid,
            json!({ "identifier": format!("ls-{n}") }),
        )]),
        _ => None,
    }
}

fn cdp_ctx(dir: &TempStateDir, cdp_url: String, timeout: Duration) -> RuntimeContext {
    let mut cfg = test_runtime_config(dir.path());
    cfg.cdp_url = Some(cdp_url);
    cfg.timeout = timeout;
    cfg.cef_timeout = timeout;
    cfg.cdp_timeout = timeout;
    RuntimeContext::new(cfg).unwrap()
}

fn basic_handler(html: String) -> RpcHandler {
    let page_state_calls = Arc::new(AtomicU64::new(0));
    Arc::new(move |id, method, session_id, params, _log| match method {
        "Target.createTarget" => vec![rpc_ok(id, session_id, json!({ "targetId": "tgt-1" }))],
        "Target.attachToTarget" => vec![rpc_ok(id, session_id, json!({ "sessionId": "sess-1" }))],
        "Target.closeTarget" => vec![rpc_ok(id, session_id, json!({ "success": true }))],
        "Page.enable"
        | "Network.enable"
        | "Fetch.enable"
        | "Fetch.continueRequest"
        | "Fetch.failRequest" => {
            vec![rpc_ok(id, session_id, json!({}))]
        }
        "Page.getFrameTree" => frame_tree_reply(id, session_id, json!({ "id": "main-frame" })),
        "Page.navigate" => {
            let nav_url = params["url"].as_str().unwrap_or("https://example.com/");
            let sid = session_id.as_deref();
            vec![
                rpc_event(
                    sid,
                    "Network.requestWillBeSent",
                    json!({ "requestId": "req-main", "frameId": "main-frame", "type": "Document", "request": { "url": nav_url } }),
                ),
                doc_response_event(
                    sid,
                    "req-main",
                    "main-frame",
                    "https://example.com/final",
                    200,
                    "text/html",
                    json!({
                        "Content-Type": "text/html; charset=utf-8",
                        "Link": "</first.css>; rel=\"stylesheet\"\n</final.md>; rel=\"alternate\"; type=\"text/markdown\""
                    }),
                ),
                rpc_event(
                    sid,
                    "Page.frameNavigated",
                    json!({ "frame": { "id": "main-frame", "url": "https://example.com/final", "urlFragment": "#section-2" } }),
                ),
                rpc_event(
                    sid,
                    "Page.navigatedWithinDocument",
                    json!({ "frameId": "main-frame", "url": "https://example.com/final-spa#section-2" }),
                ),
                rpc_ok(
                    id,
                    session_id,
                    json!({ "frameId": "main-frame", "loaderId": "req-main" }),
                ),
                rpc_event(sid, "Page.loadEventFired", json!({ "timestamp": 1.0 })),
            ]
        }
        "Kitesurf.getPageState" => {
            let seq = if page_state_calls.fetch_add(1, Ordering::Relaxed) == 0 {
                1
            } else {
                2
            };
            vec![rpc_ok(id, session_id, json!({ "seq": seq }))]
        }
        "DOM.getDocument" => vec![rpc_ok(id, session_id, json!({ "root": { "nodeId": 42 } }))],
        "DOM.getOuterHTML" => vec![rpc_ok(id, session_id, json!({ "outerHTML": html }))],
        _ => method_not_found(id, session_id),
    })
}

#[tokio::test]
async fn cdp_browser_mode_layout_off_domain_init_and_target_teardown() {
    let dir = TempStateDir::new();
    let html =
        "<html><head><title>Kitesurf</title></head><body><main>Rendered</main></body></html>"
            .to_string();
    let (base_ws, _port, log) = spawn_mock_cdp_server(basic_handler(html.clone())).await;

    let raw_cdp_url = format!("{base_ws}/devtools/browser?token=secret-tok");
    let renderer = CdpRenderer::new(raw_cdp_url.clone(), dir.path().to_path_buf(), None);
    assert_eq!(
        renderer.cdp_url_display(),
        format!("{base_ws}/devtools/browser")
    );
    assert!(!format!("{renderer:?}").contains("secret-tok"));
    assert_eq!(
        sanitize_cdp_url_for_display(&raw_cdp_url),
        format!("{base_ws}/devtools/browser")
    );

    let res = renderer
        .render(
            "https://example.com/start",
            &CdpRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert_eq!(res.html, html);
    assert_eq!(res.status_code, 200);
    assert_eq!(res.final_url, "https://example.com/final-spa#section-2");
    assert_eq!(
        res.content_type.as_deref(),
        Some("text/html; charset=utf-8")
    );
    assert!(res
        .link_header
        .as_deref()
        .is_some_and(|l| l.contains("/final.md") && l.contains(", ")));

    wait_for_close_frame(&log).await;
    let guard = log.lock().unwrap();
    assert_eq!(
        guard.request_uris[0],
        "/devtools/browser?token=secret-tok&layout=off"
    );
    assert!(guard.received_close_frame);

    let methods: Vec<&str> = guard.rpcs.iter().map(|r| r.method.as_str()).collect();
    assert!(!methods.contains(&"DOM.enable"));
    assert!(!methods.contains(&"Browser.close"));
    assert_eq!(
        methods[..9],
        [
            "Target.createBrowserContext",
            "Target.createTarget",
            "Target.attachToTarget",
            "Page.enable",
            "Network.enable",
            "Page.getFrameTree",
            "Fetch.enable",
            "Page.navigate",
            "Kitesurf.getPageState",
        ]
    );
    assert_eq!(guard.rpcs[0].params["disposeOnDetach"], json!(true));
    assert_eq!(methods.last().copied(), Some("Target.closeTarget"));
    let ps_rpc = guard
        .rpcs
        .iter()
        .find(|r| r.method == "Kitesurf.getPageState")
        .unwrap();
    assert_eq!(ps_rpc.params["targetId"], "tgt-1");
}

// Projected from a loopback recording with Chrome for Testing 159.0.8154.6,
// protocol 1.3. Page, Network and request-stage Fetch enabled. A 302 led
// to /final#part, whose load handler called history.pushState. Keep ordering,
// identity equality and the response headers under test. Replace the origin,
// frame, session and request IDs, and omit unrelated events and timestamps.
fn recorded_navigation() -> Vec<Value> {
    vec![
        json!({"method":"Network.requestWillBeSent","params":{
            "frameId":"main-frame","loaderId":"doc","requestId":"doc","type":"Document",
            "request":{"url":"https://example.com/start"}
        }}),
        json!({"method":"Network.requestWillBeSent","params":{
            "frameId":"main-frame","loaderId":"doc","requestId":"doc","type":"Document",
            "request":{"url":"https://example.com/final"},
            "redirectResponse":{"url":"https://example.com/start","status":302}
        }}),
        json!({"method":"Network.responseReceived","params":{
            "frameId":"main-frame","loaderId":"doc","requestId":"doc","type":"Document",
            "response":{"url":"https://example.com/final","status":200,"mimeType":"text/html",
                "headers":{"Content-Type":"text/html; charset=utf-8","Link":"</final.md>; rel=alternate"}}
        }}),
        json!({"result":{"frameId":"main-frame","loaderId":"doc"}}),
        json!({"method":"Page.frameNavigated","params":{"frame":{
            "id":"main-frame","loaderId":"doc","url":"https://example.com/final","urlFragment":"#part"
        }}}),
        json!({"method":"Page.navigatedWithinDocument","params":{
            "frameId":"main-frame","url":"https://example.com/final-spa#done"
        }}),
        json!({"method":"Page.loadEventFired","params":{}}),
    ]
}

async fn replay_navigation(
    events: Vec<Value>,
) -> anyhow::Result<pleb::transport::cdp::CdpRenderResult> {
    let dir = TempStateDir::new();
    let fallback = basic_handler("<html><body>Final document</body></html>".to_owned());
    let handler: RpcHandler = Arc::new(move |id, method, sid, params, log| {
        if method != "Page.navigate" {
            return fallback(id, method, sid, params, log);
        }
        events
            .iter()
            .cloned()
            .map(|mut message| {
                if message.get("result").is_some() {
                    message["id"] = json!(id);
                }
                message["sessionId"] = json!(sid);
                json_msg(message)
            })
            .collect()
    });
    let (endpoint, _, _) = spawn_mock_cdp_server(handler).await;
    CdpRenderer::new(
        format!("{endpoint}/devtools/browser"),
        dir.path().to_owned(),
        None,
    )
    .render(
        "https://example.com/start",
        &CdpRenderOptions::default(),
        Duration::from_secs(5),
    )
    .await
}

#[tokio::test]
async fn cdp_recorded_redirect_and_same_document_navigation_reject_stale_responses() {
    let observed = replay_navigation(recorded_navigation()).await.unwrap();
    assert_eq!(observed.final_url, "https://example.com/final-spa#done");
    assert_eq!(observed.status_code, 200);
    assert_eq!(
        observed.content_type.as_deref(),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        observed.link_header.as_deref(),
        Some("</final.md>; rel=alternate")
    );

    // Synthetic reorderings of the same capture. A matching frame alone,
    // request alone, or loader alone must never overrule a contradictory ID.
    for (frame, request, loader, early_ack) in [
        ("main-frame", "old", "old", true),
        ("main-frame", "old", "doc", false),
        ("main-frame", "doc", "old", true),
        ("child", "doc", "doc", false),
    ] {
        let mut events = recorded_navigation();
        let ack = events.remove(3);
        let mut stale = events[2].clone();
        stale["params"]["frameId"] = json!(frame);
        stale["params"]["requestId"] = json!(request);
        stale["params"]["loaderId"] = json!(loader);
        stale["params"]["response"] = json!({
            "url":"https://example.com/old","status":503,"mimeType":"text/plain",
            "headers":{"Server":"old","Link":"</old.md>; rel=alternate"}
        });
        // The old request was active before the recorded navigation.
        let mut prior = events[0].clone();
        prior["params"]["requestId"] = json!("old");
        prior["params"]["loaderId"] = json!("old");
        prior["params"]["request"]["url"] = json!("https://example.com/old");
        events.insert(0, prior);
        events.insert(events.len() - 1, stale);
        if loader == "old" {
            events.insert(
                events.len() - 1,
                json!({"method":"Page.frameNavigated","params":{
                    "frame":{"id":"main-frame", "loaderId":"old", "url":"https://example.com/old"}
                }}),
            );
        }
        events.insert(
            events.len() - 1,
            json!({"method":"Network.loadingFailed","params":{
                "requestId":"old","errorText":"superseded"
            }}),
        );
        events.insert(if early_ack { 0 } else { events.len() }, ack);
        let replayed = replay_navigation(events).await.unwrap();
        assert_eq!(
            replayed.status_code, observed.status_code,
            "{frame}/{request}/{loader}"
        );
        assert_eq!(replayed.final_url, observed.final_url);
        assert_eq!(replayed.content_type, observed.content_type);
        assert_eq!(replayed.link_header, observed.link_header);
    }
}

#[tokio::test]
async fn cdp_conflicting_document_identity_still_checks_the_destination() {
    for frame_event in [false, true] {
        let mut events = recorded_navigation();
        let mut conflicting = events[if frame_event { 4 } else { 2 }].clone();
        if frame_event {
            conflicting["params"]["frame"]["loaderId"] = json!("old");
            conflicting["params"]["frame"]["url"] = json!("invalid");
        } else {
            conflicting["params"]["requestId"] = json!("old");
            conflicting["params"]["response"]["url"] = json!("invalid");
        }
        events.insert(events.len() - 1, conflicting);
        let err = replay_navigation(events).await.unwrap_err();
        assert_eq!(
            transport_error_kind(&err),
            Some(TransportErrorKind::RedirectBlocked)
        );
    }
}

#[tokio::test]
async fn cdp_replayed_navigation_keeps_only_the_final_documents_headers() {
    let dir = TempStateDir::new();
    let mut receipts = Vec::new();
    for previous_document in [false, true] {
        let fallback = basic_handler("<html><body>Final document</body></html>".to_owned());
        let handler: RpcHandler = Arc::new(move |id, method, sid, params, log| {
            if method != "Page.navigate" {
                return fallback(id, method, sid, params, log);
            }
            let session = sid.as_deref();
            let frame = "main-frame";
            let request = |request: &str, url: &str| {
                rpc_event(
                    session,
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": request, "frameId": frame, "type": "Document",
                        "request": { "url": url }
                    }),
                )
            };
            let mut events = Vec::new();
            if previous_document {
                let url = "https://example.com/start";
                let headers = json!({
                    "Content-Type": "text/html; charset=utf-8", "Link": "</old.md>; rel=alternate"
                });
                events.push(request("first", url));
                events.push(doc_response_event(
                    session,
                    "first",
                    frame,
                    url,
                    200,
                    "text/html",
                    headers,
                ));
            }
            let url = "https://example.com/final";
            events.push(request("last", url));
            events.push(doc_response_event(
                session,
                "last",
                frame,
                url,
                200,
                "",
                json!({}),
            ));
            events.push(rpc_event(
                session,
                "Page.frameNavigated",
                json!({ "frame": {
                    "id": frame, "url": url, "urlFragment": "#final"
                }}),
            ));
            if previous_document {
                for (scope, child) in [(session, "other-frame"), (Some("other-session"), frame)] {
                    let other = json!({"Link": "</child>"});
                    events.push(doc_response_event(
                        scope,
                        "child",
                        child,
                        url,
                        503,
                        "text/plain",
                        other,
                    ));
                }
            }
            events.push(rpc_ok(
                id,
                sid,
                json!({ "frameId": "main-frame", "loaderId": "last" }),
            ));
            events.push(rpc_event(
                session,
                "Page.loadEventFired",
                json!({ "timestamp": 1.0 }),
            ));
            events
        });
        let (endpoint, _, _) = spawn_mock_cdp_server(handler).await;
        let renderer = CdpRenderer::new(
            format!("{endpoint}/devtools/browser"),
            dir.path().to_owned(),
            None,
        );
        let response = renderer
            .render(
                "https://example.com/start",
                &CdpRenderOptions::default(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        receipts.push((
            response.final_url,
            response.status_code,
            response.content_type,
            response.link_header,
        ));
    }
    assert_eq!(
        receipts[0],
        (
            "https://example.com/final#final".to_owned(),
            200,
            None,
            None
        )
    );
    assert_eq!(receipts[1], receipts[0]);
}

#[tokio::test]
async fn cdp_page_endpoint_preserves_tab_and_uses_set_layout_mode() {
    let dir = TempStateDir::new();
    let page_handler: RpcHandler = Arc::new(|id, method, session_id, _params, _log| match method {
        "Kitesurf.setLayoutMode" | "Page.enable" | "Network.enable" | "Fetch.enable" => {
            vec![rpc_ok(id, session_id, json!({}))]
        }
        "Page.getFrameTree" => frame_tree_reply(id, session_id, json!({ "id": "page-frame" })),
        "Page.navigate" => vec![
            doc_response_event(
                None,
                "req-1",
                "page-frame",
                "https://example.com/page",
                200,
                "text/html",
                json!({ "content-type": "text/html" }),
            ),
            rpc_ok(id, session_id, json!({ "frameId": "page-frame" })),
            rpc_event(None, "Page.loadEventFired", json!({ "timestamp": 1.0 })),
        ],
        "DOM.getDocument" => vec![rpc_ok(id, session_id, json!({ "root": { "nodeId": 7 } }))],
        "DOM.getOuterHTML" => vec![rpc_ok(
            id,
            session_id,
            json!({ "outerHTML": "<html><body><p>Page Mode</p></body></html>" }),
        )],
        // Kitesurf.getPageState returns -32601 -> triggers 250ms fallback cleanly.
        _ => method_not_found(id, session_id),
    });

    let (base_ws, _port, log) = spawn_mock_cdp_server(page_handler).await;
    let renderer = CdpRenderer::new(
        format!("{base_ws}/devtools/page/tab-abc"),
        dir.path().to_path_buf(),
        None,
    );

    let res = renderer
        .render(
            "https://example.com/page",
            &CdpRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(res.status_code, 200);
    assert!(res.html.contains("Page Mode"));

    wait_for_close_frame(&log).await;
    let guard = log.lock().unwrap();
    assert_eq!(guard.request_uris[0], "/devtools/page/tab-abc");
    assert!(guard.received_close_frame);

    let methods: Vec<&str> = guard.rpcs.iter().map(|r| r.method.as_str()).collect();
    assert!(methods.contains(&"Kitesurf.setLayoutMode"));
    assert!(!methods.contains(&"Target.createTarget"));
    assert!(!methods.contains(&"Target.attachToTarget"));
    assert!(!methods.contains(&"Target.closeTarget"));
    assert!(!methods.contains(&"Browser.close"));
    for rpc in &guard.rpcs {
        assert!(rpc.session_id.is_none());
    }
    let set_layout = guard
        .rpcs
        .iter()
        .find(|r| r.method == "Kitesurf.setLayoutMode")
        .unwrap();
    assert_eq!(set_layout.params["mode"], "off");
}

#[tokio::test]
async fn cdp_navigate_error_text_fails_fast_and_still_closes_owned_target() {
    let dir = TempStateDir::new();
    let fail_handler: RpcHandler = Arc::new(|id, method, sid, _params, _log| match method {
        "Page.navigate" => vec![rpc_ok(
            id,
            sid,
            json!({ "errorText": "net::ERR_NAME_NOT_RESOLVED" }),
        )],
        _ => default_browser_rpc(id, method, sid, "tgt-fail", "sess-fail", "mf")
            .unwrap_or_else(|| method_not_found(id, sid)),
    });

    let (base_ws, _port, log) = spawn_mock_cdp_server(fail_handler).await;
    let renderer = CdpRenderer::new(
        format!("{base_ws}/devtools/browser"),
        dir.path().to_path_buf(),
        None,
    );

    let err = renderer
        .render(
            "https://does-not-exist.invalid/",
            &CdpRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&err),
        Some(TransportErrorKind::LoadError)
    );

    wait_for_close_frame(&log).await;
    let guard = log.lock().unwrap();
    let methods: Vec<&str> = guard.rpcs.iter().map(|r| r.method.as_str()).collect();
    assert!(methods.contains(&"Target.closeTarget"));
    assert!(guard.received_close_frame);
}

#[tokio::test]
async fn cdp_wait_for_selector_polling_and_error_classification() {
    let dir = TempStateDir::new();
    let polls = Arc::new(AtomicU64::new(0));
    let doc_id = Arc::new(AtomicU64::new(99));
    let selector_handler: RpcHandler =
        Arc::new(move |id, method, sid, params, _log| match method {
            "Page.navigate" => vec![
                doc_response_event(
                    sid.as_deref(),
                    "r1",
                    "mf",
                    "https://example.com/",
                    200,
                    "",
                    json!({}),
                ),
                rpc_ok(id, sid, json!({})),
                rpc_event(sid.as_deref(), "Page.loadEventFired", json!({})),
            ],
            "DOM.getDocument" => vec![rpc_ok(
                id,
                sid,
                json!({ "root": { "nodeId": doc_id.fetch_add(1, Ordering::Relaxed) } }),
            )],
            "DOM.querySelector" => match params["selector"].as_str().unwrap_or("") {
                ".kitesurf-bad" => vec![rpc_ok(
                    id,
                    sid,
                    json!({ "nodeId": 0, "error": "SyntaxError: bad selector" }),
                )],
                ".chrome-bad" => vec![rpc_err(
                    id,
                    sid,
                    -32000,
                    "DOM Error while querying selector",
                )],
                "*" if matches!(params["nodeId"].as_u64(), Some(100 | 101)) => {
                    vec![rpc_err(id, sid, -32000, "Node with given id not found")]
                }
                "*" => vec![rpc_ok(id, sid, json!({ "nodeId": 123 }))],
                _ => match polls.fetch_add(1, Ordering::Relaxed) {
                    0 => vec![rpc_ok(id, sid, json!({ "nodeId": 0 }))],
                    1 | 2 => vec![rpc_err(id, sid, -32000, "Node with given id not found")],
                    _ => vec![rpc_ok(id, sid, json!({ "nodeId": 123 }))],
                },
            },
            "DOM.getOuterHTML" => vec![rpc_ok(
                id,
                sid,
                json!({ "outerHTML": "<html><body><div class='ready'>OK</div></body></html>" }),
            )],
            "Kitesurf.getPageState" => method_not_found(id, sid),
            _ => default_browser_rpc(id, method, sid, "t1", "s1", "mf")
                .unwrap_or_else(|| method_not_found(id, sid)),
        });

    let (base_ws, _port, log) = spawn_mock_cdp_server(selector_handler).await;
    let renderer = CdpRenderer::new(
        format!("{base_ws}/devtools/browser"),
        dir.path().to_path_buf(),
        None,
    );
    let render_sel = |sel: &str| {
        let opts = CdpRenderOptions {
            wait_for_selector: Some(sel.to_string()),
            ..Default::default()
        };
        let renderer = &renderer;
        async move {
            renderer
                .render("https://example.com/", &opts, Duration::from_secs(5))
                .await
        }
    };

    // 1. Pre-flight invalid syntax must fail before opening a WebSocket.
    let invalid_err = render_sel("div[").await.unwrap_err();
    assert_eq!(
        transport_error_kind(&invalid_err),
        Some(TransportErrorKind::InvalidSelector)
    );
    assert!(log.lock().unwrap().request_uris.is_empty());

    // 2. Transient retry -> success.
    assert!(render_sel(".ready")
        .await
        .unwrap()
        .html
        .contains("class='ready'"));
    // 3. Kitesurf in-band result.error -> InvalidSelector.
    assert_eq!(
        transport_error_kind(&render_sel(".kitesurf-bad").await.unwrap_err()),
        Some(TransportErrorKind::InvalidSelector)
    );
    // 4. Chrome -32000 "DOM Error while querying" -> InvalidSelector.
    assert_eq!(
        transport_error_kind(&render_sel(".chrome-bad").await.unwrap_err()),
        Some(TransportErrorKind::InvalidSelector)
    );
}

#[tokio::test]
async fn cdp_fetch_interception_blocks_ssrf_and_self_ssrf_and_wss_local_targets() {
    let dir = TempStateDir::new();
    let ssrf_url = Arc::new(Mutex::new(
        "http://169.254.169.254/latest/meta-data".to_string(),
    ));
    let ssrf_url_bg = Arc::clone(&ssrf_url);
    let handler: RpcHandler = Arc::new(move |id, method, sid, _params, _log| match method {
        "Page.navigate" => {
            let blocked = ssrf_url_bg.lock().unwrap().clone();
            vec![
                rpc_event(
                    sid.as_deref(),
                    "Fetch.requestPaused",
                    json!({ "requestId": "pause-1", "frameId": "mf", "resourceType": "Document", "request": { "url": blocked } }),
                ),
                rpc_ok(
                    id,
                    sid,
                    json!({ "errorText": "net::ERR_BLOCKED_BY_CLIENT" }),
                ),
            ]
        }
        _ => default_browser_rpc(id, method, sid, "t-ssrf", "s-ssrf", "mf")
            .unwrap_or_else(|| method_not_found(id, sid)),
    });

    let (base_ws, cdp_port, log) = spawn_mock_cdp_server(handler).await;
    let renderer = CdpRenderer::new(
        format!("{base_ws}/devtools/browser"),
        dir.path().to_path_buf(),
        None,
    );

    // 1. Fetch.requestPaused targeting cloud IMDS fails closed via Fetch.failRequest(BlockedByClient).
    let imds_err = renderer
        .render(
            "https://example.com/start",
            &CdpRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&imds_err),
        Some(TransportErrorKind::RedirectBlocked)
    );
    {
        let guard = log.lock().unwrap();
        let fail_rpc = guard
            .rpcs
            .iter()
            .find(|r| r.method == "Fetch.failRequest")
            .unwrap();
        assert_eq!(fail_rpc.params["errorReason"], "BlockedByClient");
        assert_eq!(fail_rpc.params["requestId"], "pause-1");
    }

    // 2. Fetch.requestPaused targeting self CDP port is blocked even when initial URL was public.
    *ssrf_url.lock().unwrap() = format!("http://127.0.0.1:{cdp_port}/devtools/browser");
    let self_pause_err = renderer
        .render(
            "https://example.com/start",
            &CdpRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&self_pause_err),
        Some(TransportErrorKind::RedirectBlocked)
    );

    // 3. Direct self-SSRF target URL rejected before opening WS, even if allow_local_targets=true.
    let direct_self_err = renderer
        .render(
            &format!("http://127.0.0.1:{cdp_port}/devtools/version"),
            &CdpRenderOptions {
                allow_local_targets: true,
                ..Default::default()
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&direct_self_err),
        Some(TransportErrorKind::RedirectBlocked)
    );

    // 4. Remote wss:// endpoint refuses local/private targets pre-flight.
    let wss_renderer = CdpRenderer::new(
        "wss://cdp.example.com/devtools/browser",
        dir.path().to_path_buf(),
        None,
    );
    let wss_local_err = wss_renderer
        .render(
            "http://10.0.0.5/internal",
            &CdpRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&wss_local_err),
        Some(TransportErrorKind::RedirectBlocked)
    );
}

#[tokio::test]
async fn cdp_dom_get_outer_html_retry_max_bytes_and_flood_guard() {
    let dir = TempStateDir::new();
    let html_attempts = Arc::new(AtomicU64::new(0));
    let html_payload = Arc::new(Mutex::new(
        "<html><body><main>Recovered</main></body></html>".to_string(),
    ));
    let flood = Arc::new(Mutex::new(false));
    let (attempts_bg, payload_bg, flood_bg) = (
        Arc::clone(&html_attempts),
        Arc::clone(&html_payload),
        Arc::clone(&flood),
    );

    let handler: RpcHandler = Arc::new(move |id, method, sid, _params, _log| match method {
        "Page.navigate" if *flood_bg.lock().unwrap() => {
            let mut out = Vec::with_capacity(MAX_UNSOLICITED_EVENTS + 5);
            for i in 0..=(MAX_UNSOLICITED_EVENTS + 1) {
                out.push(rpc_event(
                    sid.as_deref(),
                    "Network.requestWillBeSent",
                    json!({ "requestId": format!("spam-{i}"), "request": { "url": "https://example.com/a" } }),
                ));
            }
            out.push(rpc_ok(id, sid, json!({})));
            out
        }
        "Page.navigate" => vec![
            doc_response_event(
                sid.as_deref(),
                "r-a",
                "mf",
                "https://example.com/ax",
                200,
                "",
                json!({}),
            ),
            rpc_ok(id, sid, json!({})),
            rpc_event(sid.as_deref(), "Page.loadEventFired", json!({})),
        ],
        "DOM.getDocument" => vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 10 } }))],
        "DOM.getOuterHTML" if attempts_bg.fetch_add(1, Ordering::Relaxed) == 0 => {
            vec![rpc_err(id, sid, -32000, "Node disappeared")]
        }
        "DOM.getOuterHTML" => vec![rpc_ok(
            id,
            sid,
            json!({ "outerHTML": payload_bg.lock().unwrap().clone() }),
        )],
        "Kitesurf.getPageState" => method_not_found(id, sid),
        _ => default_browser_rpc(id, method, sid, "t-a", "s-a", "mf")
            .unwrap_or_else(|| method_not_found(id, sid)),
    });

    let (base_ws, _port, _log) = spawn_mock_cdp_server(handler).await;
    let renderer = CdpRenderer::new(
        format!("{base_ws}/devtools/browser"),
        dir.path().to_path_buf(),
        None,
    );

    // 1. Stale-node retry succeeds on second attempt.
    let res = renderer
        .render(
            "https://example.com/ax",
            &CdpRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(res.html.contains("Recovered"));

    // 2. Oversized HTML exceeds max_response_bytes -> ResponseTooLargeError.
    *html_payload.lock().unwrap() = "x".repeat(512);
    let large_err = renderer
        .render(
            "https://example.com/ax",
            &CdpRenderOptions {
                max_response_bytes: 128,
                ..Default::default()
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(large_err.is::<ResponseTooLargeError>());

    // 3. Event flood guard -> TransportErrorKind::ResponseTooLarge.
    *flood.lock().unwrap() = true;
    let flood_err = renderer
        .render(
            "https://example.com/ax",
            &CdpRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&flood_err),
        Some(TransportErrorKind::ResponseTooLarge)
    );
}

#[tokio::test]
async fn cdp_proxy_non_101_sanitization_access_credentials_and_url_validation() {
    let dir = TempStateDir::new();

    // 1. Proxy configured refuses CDP before connecting.
    let proxy_err = CdpRenderer::new(
        "ws://127.0.0.1:9222/devtools/browser",
        dir.path().to_path_buf(),
        Some("http://127.0.0.1:8888".to_string()),
    )
    .render(
        "https://example.com/",
        &CdpRenderOptions::default(),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(
        transport_error_kind(&proxy_err),
        Some(TransportErrorKind::Network)
    );

    // 2. Non-101 HTTP upgrade omits response headers and body.
    let http_srv = MockHttpServer::spawn(|_| {
        MockHttpResponse::build(
            "403 Forbidden",
            "",
            &[("X-Secret-Access", "internal-secret")],
            b"SENSITIVE_BODY_LEAK_123",
        )
    })
    .await;
    let non_101_err = CdpRenderer::new(
        format!("ws://127.0.0.1:{}/devtools/browser", http_srv.port()),
        dir.path().to_path_buf(),
        None,
    )
    .render(
        "https://example.com/",
        &CdpRenderOptions::default(),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    let msg = non_101_err.to_string();
    assert_eq!(
        transport_error_kind(&non_101_err),
        Some(TransportErrorKind::Network)
    );
    assert!(msg.contains("403"));
    assert!(!msg.contains("X-Secret-Access"));
    assert!(!msg.contains("internal-secret"));
    assert!(!msg.contains("SENSITIVE_BODY_LEAK_123"));

    // 3. ws:// remote host is rejected; ws:// loopback ignores Access credentials;
    //    wss:// with partial Access credentials fails loud with missing secret key.
    assert!(validate_cdp_url("ws://remote.example.com/devtools/browser").is_err());
    assert!(validate_cdp_url("http://127.0.0.1:9222/devtools/browser").is_err());

    set_credential(
        dir.path(),
        CredentialProvider::CdpAccessClientId,
        "cid-only",
        CredentialStorage::File,
    )
    .unwrap();

    let (base_ws, _port, log) = spawn_mock_cdp_server(basic_handler(
        "<html><body><main>Loopback</main></body></html>".to_string(),
    ))
    .await;
    let ws_ok = CdpRenderer::new(
        format!("{base_ws}/devtools/browser"),
        dir.path().to_path_buf(),
        None,
    )
    .render(
        "https://example.com/start",
        &CdpRenderOptions::default(),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(ws_ok.html.contains("Loopback"));
    assert!(!log.lock().unwrap().request_headers[0].contains_key("cf-access-client-id"));

    let wss_partial = CdpRenderer::new(
        "wss://cdp.example.com/devtools/browser",
        dir.path().to_path_buf(),
        None,
    )
    .render(
        "https://example.com/start",
        &CdpRenderOptions::default(),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(
        transport_error_kind(&wss_partial),
        Some(TransportErrorKind::Network)
    );
    assert!(wss_partial.to_string().contains("cdp-access-client-secret"));
    let _ = RenderMode::Cdp;
}

#[tokio::test]
async fn passive_attach_enforces_outbound_rpc_allowlist_and_ignores_fetch_pause_events() {
    let dir = TempStateDir::new();
    let html = concat!(
        "<!doctype html><html><head><title>Attached Doc</title></head>",
        "<body><main><h1>Attached</h1><p>Logged in dashboard content.</p>",
        "<div role=\"tablist\">",
        "<button role=\"tab\" aria-controls=\"p1\" aria-selected=\"true\">One</button>",
        "<button role=\"tab\" aria-controls=\"p2\" aria-selected=\"false\">Two</button>",
        "</div>",
        "<div id=\"p1\" role=\"tabpanel\"><p>Visible one.</p></div>",
        "<div id=\"p2\" role=\"tabpanel\" hidden><p>Hidden two.</p></div>",
        "</main></body></html>"
    )
    .to_string();

    let handler: RpcHandler = Arc::new(move |id, method, sid, _params, _log| match method {
        "Page.enable" | "DOM.enable" => vec![
            rpc_event(
                sid.as_deref(),
                "Fetch.requestPaused",
                json!({ "requestId": "req-unsolicited", "request": { "url": "https://portal.example.com/" } }),
            ),
            rpc_ok(id, sid, json!({})),
        ],
        "Page.getFrameTree" => frame_tree_reply(
            id,
            sid,
            json!({
                "id": "main-frame-1", "loaderId": "loader-alpha",
                "url": "https://portal.example.com/app", "urlFragment": "#panel",
                "securityOrigin": "https://portal.example.com", "mimeType": "text/html"
            }),
        ),
        "DOM.getDocument" => vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 7 } }))],
        "DOM.getOuterHTML" => vec![rpc_ok(id, sid, json!({ "outerHTML": html }))],
        "DOM.querySelector" => vec![rpc_ok(id, sid, json!({ "nodeId": 42 }))],
        _ => method_not_found(id, sid),
    });

    let (base_ws, _port, log) = spawn_mock_cdp_server(handler).await;
    let res = CdpRenderer::new(
        format!("{base_ws}/devtools/page/tab-123"),
        dir.path().to_path_buf(),
        None,
    )
    .render_attached(
        Some("https://portal.example.com/"),
        &CdpRenderOptions {
            wait_for_selector: Some("main".to_string()),
            ..Default::default()
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(res.final_url, "https://portal.example.com/app#panel");
    assert!(res.html.contains("Logged in dashboard content."));
    wait_for_close_frame(&log).await;

    {
        let guard = log.lock().unwrap();
        assert_eq!(guard.request_uris, vec!["/devtools/page/tab-123"]);
        let methods: Vec<&str> = guard.rpcs.iter().map(|r| r.method.as_str()).collect();
        for required in [
            "Page.enable",
            "Page.getFrameTree",
            "DOM.getDocument",
            "DOM.getOuterHTML",
        ] {
            assert!(
                methods.contains(&required),
                "missing required passive method {required} in {methods:?}"
            );
        }
        for forbidden in [
            "Fetch.enable",
            "Fetch.continueRequest",
            "Fetch.failRequest",
            "Network.enable",
            "Page.navigate",
            "Kitesurf.setLayoutMode",
            "Target.createTarget",
            "Target.attachToTarget",
            "Target.closeTarget",
            "Browser.close",
        ] {
            assert!(
                !methods.contains(&forbidden),
                "forbidden method {forbidden} sent during passive attach: {methods:?}"
            );
        }
        assert!(guard.received_close_frame);
    }

    // Abrupt WebSocket EOF mid-attach fails cleanly with zero forbidden RPCs.
    let drop_handler: RpcHandler = Arc::new(|id, method, sid, _params, _log| match method {
        "Page.enable" | "DOM.enable" => vec![rpc_ok(id, sid, json!({}))],
        "Page.getFrameTree" => frame_tree_reply(
            id,
            sid,
            json!({
                "id": "main-frame-1", "loaderId": "loader-alpha",
                "url": "https://portal.example.com/app", "securityOrigin": "https://portal.example.com"
            }),
        ),
        "DOM.getDocument" => vec![Message::Close],
        _ => vec![],
    });
    let (drop_ws, _p, drop_log) = spawn_mock_cdp_server(drop_handler).await;
    let drop_err = CdpRenderer::new(
        format!("{drop_ws}/devtools/page/drop-1"),
        dir.path().to_path_buf(),
        None,
    )
    .render_attached(None, &CdpRenderOptions::default(), Duration::from_secs(5))
    .await
    .unwrap_err();
    assert!(
        matches!(
            transport_error_kind(&drop_err),
            Some(TransportErrorKind::Network | TransportErrorKind::LoadError)
        ),
        "unexpected drop err: {drop_err}"
    );
    let drop_methods: Vec<String> = drop_log
        .lock()
        .unwrap()
        .rpcs
        .iter()
        .map(|r| r.method.clone())
        .collect();
    assert!(!drop_methods
        .iter()
        .any(|m| m.starts_with("Target.") || m.starts_with("Fetch.") || m == "Browser.close"));
}

#[cfg(target_os = "linux")]
fn history_observer(dir: &TempStateDir) -> std::fs::File {
    use std::os::fd::FromRawFd;
    let path = std::ffi::CString::new(dir.join("history").as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: own the fresh descriptor. The NUL-terminated path stays alive
    // through the call and names only the temporary fixture's history folder.
    unsafe {
        let fd = libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK);
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        let file = std::fs::File::from_raw_fd(fd);
        let watch = libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_OPEN | libc::IN_ACCESS);
        assert!(watch >= 0, "{}", std::io::Error::last_os_error());
        file
    }
}

#[tokio::test]
async fn passive_attach_skips_history_access_while_navigation_records_once() {
    use pleb::history::{list_history, update_history_config, HistoryConfigUpdate, HistoryMode};
    #[cfg(target_os = "linux")]
    use std::io::Read;

    let dir = TempStateDir::new();
    update_history_config(
        dir.path(),
        HistoryConfigUpdate {
            mode: Some(HistoryMode::Metadata),
            include_local: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    let handler: RpcHandler = Arc::new(|id, method, sid, _, _| match method {
        "Page.enable" | "DOM.enable" => vec![rpc_ok(id, sid, json!({}))],
        "Page.getFrameTree" => frame_tree_reply(
            id,
            sid,
            json!({
                "id": "main", "loaderId": "session", "url": "https://portal.example.com/app",
                "securityOrigin": "https://portal.example.com", "mimeType": "text/html"
            }),
        ),
        "DOM.getDocument" => vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 7 } }))],
        "DOM.getOuterHTML" => vec![rpc_ok(
            id,
            sid,
            json!({
                "outerHTML": "<html><main><h1>Portal</h1><p>Only visible in this tab.</p></main></html>"
            }),
        )],
        _ => method_not_found(id, sid),
    });
    let (ws, _, _) = spawn_mock_cdp_server(handler).await;
    let ctx = cdp_ctx(
        &dir,
        format!("{ws}/devtools/page/view"),
        Duration::from_secs(5),
    );
    #[cfg(target_os = "linux")]
    let mut events = history_observer(&dir);
    let attached = fetch_target(
        &ctx,
        FetchTarget::AttachCdp {
            expected_origin: None,
        },
        &FetchOptions {
            render: RenderMode::Cdp,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(attached.strategy, "cdp_attach");
    #[cfg(target_os = "linux")]
    assert_eq!(
        events.read(&mut [0; 4096]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    let server = MockHttpServer::spawn(|_| {
        MockHttpResponse::html(
            "<html><main><h1>Public manual</h1><p>Read the manual.</p></main></html>",
        )
    })
    .await;
    let url = server.url("/manual");
    let direct = fetch_target(
        &ctx,
        FetchTarget::Navigate(url.clone()),
        &FetchOptions {
            render: RenderMode::Cronet,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(direct.url, url);
    #[cfg(target_os = "linux")]
    assert!(
        events.read(&mut [0; 4096]).unwrap() > 0,
        "missing history observer control"
    );
    let records = list_history(dir.path(), &Default::default())
        .unwrap()
        .records;
    let [only] = records.as_slice() else {
        panic!("expected one receipt: {records:?}")
    };
    let pleb::history::HistoryPayload::Fetch(fetch) = &only.payload else {
        panic!("expected a fetch receipt")
    };
    assert_eq!(fetch.request_url, url);
}

#[tokio::test]
async fn passive_attach_aborts_on_all_three_toctou_document_swaps() {
    let dir = TempStateDir::new();

    // Case A: `Page.frameNavigated` arrives during `--wait-for-selector` polling.
    let polls_a = Arc::new(AtomicU64::new(0));
    let handler_a: RpcHandler = Arc::new(move |id, method, sid, _params, _log| match method {
        "Page.enable" | "DOM.enable" => vec![rpc_ok(id, sid, json!({}))],
        "Page.getFrameTree" => frame_tree_reply(
            id,
            sid,
            json!({ "id": "main-a", "loaderId": "ldr-a1", "url": "https://portal.example.com/step1", "securityOrigin": "https://portal.example.com" }),
        ),
        "DOM.getDocument" => vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 1 } }))],
        "DOM.getOuterHTML" => vec![rpc_ok(
            id,
            sid,
            json!({ "outerHTML": "<html><body>Initial</body></html>" }),
        )],
        "DOM.querySelector" if polls_a.fetch_add(1, Ordering::Relaxed) == 0 => vec![
            rpc_event(
                sid.as_deref(),
                "Page.frameNavigated",
                json!({ "frame": { "id": "main-a", "loaderId": "ldr-a2", "url": "https://portal.example.com/step2" } }),
            ),
            rpc_ok(id, sid, json!({ "nodeId": 0 })),
        ],
        "DOM.querySelector" => vec![rpc_ok(id, sid, json!({ "nodeId": 22 }))],
        _ => method_not_found(id, sid),
    });
    let (ws_a, _p, _l) = spawn_mock_cdp_server(handler_a).await;
    let err_a = CdpRenderer::new(
        format!("{ws_a}/devtools/page/a"),
        dir.path().to_path_buf(),
        None,
    )
    .render_attached(
        Some("https://portal.example.com/step1"),
        &CdpRenderOptions {
            wait_for_selector: Some(".ready".to_string()),
            ..Default::default()
        },
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(
        transport_error_kind(&err_a),
        Some(TransportErrorKind::LoadError)
    );

    // Case B: Tab navigates away and back to the exact same URL (new `loaderId`) before final `Page.getFrameTree`.
    let tree_c = Arc::new(AtomicU64::new(0));
    let handler_c: RpcHandler = Arc::new(move |id, method, sid, _params, _log| match method {
        "Page.enable" | "DOM.enable" => vec![rpc_ok(id, sid, json!({}))],
        "Page.getFrameTree" => {
            let loader = if matches!(tree_c.fetch_add(1, Ordering::Relaxed), 0 | 1) {
                "ldr-c1"
            } else {
                "ldr-c-reloaded"
            };
            frame_tree_reply(
                id,
                sid,
                json!({ "id": "main-c", "loaderId": loader, "url": "https://portal.example.com/same", "securityOrigin": "https://portal.example.com" }),
            )
        }
        "DOM.getDocument" => vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 1 } }))],
        "DOM.getOuterHTML" => vec![rpc_ok(
            id,
            sid,
            json!({ "outerHTML": "<html><body>Round trip</body></html>" }),
        )],
        _ => method_not_found(id, sid),
    });
    let (ws_c, _p, _l) = spawn_mock_cdp_server(handler_c).await;
    let err_c = CdpRenderer::new(
        format!("{ws_c}/devtools/page/c"),
        dir.path().to_path_buf(),
        None,
    )
    .render_attached(
        Some("https://portal.example.com/same"),
        &CdpRenderOptions::default(),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert_eq!(
        transport_error_kind(&err_c),
        Some(TransportErrorKind::LoadError)
    );
}

#[tokio::test]
async fn passive_attach_guards_endpoints_and_frame_binding() {
    let dir = TempStateDir::new();

    // 1. Endpoint URL validations reject non-page/remote/ambiguous CDP endpoints.
    for bad in [
        "ws://127.0.0.1:9222/devtools/browser",
        "ws://127.0.0.1:9222/devtools/page/",
        "ws://127.0.0.1:9222/devtools/page/a/b",
        "wss://cdp.example.com/devtools/page/abc",
        "http://127.0.0.1:9222/devtools/page/abc",
    ] {
        assert!(
            validate_loopback_page_cdp_url(bad).is_err(),
            "expected validate_loopback_page_cdp_url to reject {bad}"
        );
    }
    assert!(validate_loopback_page_cdp_url("ws://127.0.0.1:9222/devtools/page/TAB-42").is_ok());

    // 2. Frame binding failures and oversized HTML reply.
    let frame_override = Arc::new(Mutex::new(json!({
        "id": "main-1", "loaderId": "ldr-1", "url": "https://portal.example.com/app", "securityOrigin": "https://portal.example.com"
    })));
    let html_override = Arc::new(Mutex::new(
        "<html><body><main><p>Bound OK</p></main></body></html>".to_string(),
    ));
    let (f_bg, h_bg) = (Arc::clone(&frame_override), Arc::clone(&html_override));
    let handler: RpcHandler = Arc::new(move |id, method, sid, _params, _log| match method {
        "Page.enable" | "DOM.enable" => vec![rpc_ok(id, sid, json!({}))],
        "Page.getFrameTree" => frame_tree_reply(id, sid, f_bg.lock().unwrap().clone()),
        "DOM.getDocument" => vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 1 } }))],
        "DOM.getOuterHTML" => vec![rpc_ok(
            id,
            sid,
            json!({ "outerHTML": h_bg.lock().unwrap().clone() }),
        )],
        _ => method_not_found(id, sid),
    });

    let (base_ws, _port, _log) = spawn_mock_cdp_server(handler).await;
    let renderer = CdpRenderer::new(
        format!("{base_ws}/devtools/page/main-1"),
        dir.path().to_path_buf(),
        None,
    );

    let ok = renderer
        .render_attached(
            Some("https://portal.example.com/"),
            &CdpRenderOptions::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(ok.html.contains("Bound OK"));

    // Oversized HTML reply triggers `ResponseTooLarge`.
    *html_override.lock().unwrap() = "x".repeat(4096);
    let over = renderer
        .render_attached(
            Some("https://portal.example.com/"),
            &CdpRenderOptions {
                max_response_bytes: 512,
                ..Default::default()
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(over.is::<ResponseTooLargeError>());
    *html_override.lock().unwrap() =
        "<html><body><main><p>Bound OK</p></main></body></html>".to_string();

    // Missing loaderId -> ProtocolMismatch.
    *frame_override.lock().unwrap() = json!({
        "id": "main-1", "loaderId": "", "url": "https://portal.example.com/app", "securityOrigin": "https://portal.example.com"
    });
    assert_eq!(
        transport_error_kind(
            &renderer
                .render_attached(None, &CdpRenderOptions::default(), Duration::from_secs(5))
                .await
                .unwrap_err()
        ),
        Some(TransportErrorKind::ProtocolMismatch)
    );

    // Non-empty unreachableUrl -> LoadError.
    *frame_override.lock().unwrap() = json!({
        "id": "main-1", "loaderId": "ldr-1", "url": "chrome-error://chromewebdata/", "unreachableUrl": "https://portal.example.com/app"
    });
    assert_eq!(
        transport_error_kind(
            &renderer
                .render_attached(None, &CdpRenderOptions::default(), Duration::from_secs(5))
                .await
                .unwrap_err()
        ),
        Some(TransportErrorKind::LoadError)
    );

    // Non-HTTP URLs (`chrome://settings`, `about:blank`) rejected.
    for non_http in ["chrome://settings", "about:blank"] {
        *frame_override.lock().unwrap() =
            json!({ "id": "main-1", "loaderId": "ldr-1", "url": non_http });
        let err = renderer
            .render_attached(None, &CdpRenderOptions::default(), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            transport_error_kind(&err),
            Some(TransportErrorKind::LoadError),
            "expected LoadError for {non_http}, got {err}"
        );
    }

    // Mismatched expected origin -> RedirectBlocked.
    *frame_override.lock().unwrap() = json!({
        "id": "main-1", "loaderId": "ldr-1", "url": "https://other.example.com/app", "securityOrigin": "https://other.example.com"
    });
    assert_eq!(
        transport_error_kind(
            &renderer
                .render_attached(
                    Some("https://portal.example.com/app"),
                    &CdpRenderOptions::default(),
                    Duration::from_secs(5)
                )
                .await
                .unwrap_err()
        ),
        Some(TransportErrorKind::RedirectBlocked)
    );

    // Opaque `"null"` securityOrigin -> RedirectBlocked.
    *frame_override.lock().unwrap() = json!({
        "id": "main-1", "loaderId": "ldr-1", "url": "https://portal.example.com/sandbox", "securityOrigin": "null"
    });
    assert_eq!(
        transport_error_kind(
            &renderer
                .render_attached(
                    Some("https://portal.example.com/"),
                    &CdpRenderOptions::default(),
                    Duration::from_secs(5)
                )
                .await
                .unwrap_err()
        ),
        Some(TransportErrorKind::RedirectBlocked)
    );
}

#[tokio::test]
async fn passive_attach_classification_site_cache_isolation_and_cli_envelopes() {
    let dir = TempStateDir::new();
    let initial_cache_bytes =
        br#"{"https://portal.example.com":{"prefer_cef":true,"updated_at_epoch_s":1700000000}}"#;
    let site_cache_path = dir.write_file("site-cache.json", initial_cache_bytes);

    let mode = Arc::new(Mutex::new("ok"));
    let frame_url = Arc::new(Mutex::new("https://portal.example.com/dashboard"));
    let query_calls = Arc::new(AtomicU64::new(0));
    let (mode_bg, url_bg, qc_bg) = (
        Arc::clone(&mode),
        Arc::clone(&frame_url),
        Arc::clone(&query_calls),
    );
    let handler: RpcHandler = Arc::new(move |id, method, sid, _params, _log| match method {
        "Page.enable" | "DOM.enable" => vec![rpc_ok(id, sid, json!({}))],
        "Page.getFrameTree" => {
            let url = *url_bg.lock().unwrap();
            let origin = if url.starts_with("https://other.") {
                "https://other.example.com"
            } else {
                "https://portal.example.com"
            };
            frame_tree_reply(
                id,
                sid,
                json!({ "id": "main-cls", "loaderId": "ldr-cls", "url": url, "securityOrigin": origin, "mimeType": "text/html" }),
            )
        }
        "DOM.getDocument" => vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 1 } }))],
        "DOM.getOuterHTML" => {
            let html = match *mode_bg.lock().unwrap() {
                "cloudflare" => {
                    "<html><head><title>Just a moment...</title></head><body><div id=\"cf-wrapper\">Checking your browser before accessing... Enable JavaScript and cookies to continue</div><script src=\"/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1\"></script></body></html>"
                }
                "login" => {
                    "<html><head><title>Sign In</title></head><body><main><form action=\"/login\"><label>Email<input type=\"email\"></label><label>Password<input type=\"password\"></label><button type=\"submit\">Sign in</button></form></main></body></html>"
                }
                _ => {
                    "<html><head><title>Portal</title></head><body><main><h1>Portal</h1><p>Loaded portal metrics report.</p><div role=\"tablist\"><button role=\"tab\" aria-controls=\"t1\" aria-selected=\"true\">Overview</button><button role=\"tab\" aria-controls=\"t2\" aria-selected=\"false\">Audit</button></div><div id=\"t1\" role=\"tabpanel\"><p>Overview body.</p></div><div id=\"t2\" role=\"tabpanel\" hidden><p>Audit log rows.</p></div></main></body></html>"
                }
            };
            vec![rpc_ok(id, sid, json!({ "outerHTML": html }))]
        }
        "DOM.querySelector" => {
            qc_bg.fetch_add(1, Ordering::Relaxed);
            vec![rpc_ok(id, sid, json!({ "nodeId": 0 }))]
        }
        _ => method_not_found(id, sid),
    });

    let (base_ws, _port, _log) = spawn_mock_cdp_server(handler).await;
    let cdp_page_url = format!("{base_ws}/devtools/page/cls-1");
    let ctx = cdp_ctx(&dir, cdp_page_url.clone(), Duration::from_secs(5));
    let attach_opts = FetchOptions {
        render: RenderMode::Cdp,
        ..Default::default()
    };

    // 1. Success attaches with `strategy = "cdp_attach"`, `status_code = 0`, `escalated = false`, and UI gates.
    let ok = fetch_target(
        &ctx,
        FetchTarget::AttachCdp {
            expected_origin: None,
        },
        &attach_opts,
    )
    .await
    .unwrap();
    assert_eq!(ok.strategy, "cdp_attach");
    assert_eq!(ok.status_code, 0);
    assert!(!ok.escalated);
    assert_eq!(ok.url, "https://portal.example.com/dashboard");
    assert_eq!(ok.ui_gates.len(), 1);
    assert_eq!(
        std::fs::read(&site_cache_path).unwrap(),
        initial_cache_bytes
    );

    // 2. Challenge interstitial fails fast BEFORE any `--wait-for-selector` polling expires!
    *mode.lock().unwrap() = "cloudflare";
    let t0 = std::time::Instant::now();
    let ch_err = fetch_target(
        &ctx,
        FetchTarget::AttachCdp {
            expected_origin: Some("https://portal.example.com/".to_string()),
        },
        &FetchOptions {
            render: RenderMode::Cdp,
            wait_for_selector: Some(".never-appears".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "challenge waited on selector timeout"
    );
    assert_eq!(query_calls.load(Ordering::Relaxed), 0);
    assert!(
        matches!(ch_err, FetchError::Challenge { status: 0, .. }),
        "expected Challenge(status=0), got {ch_err:?}"
    );
    assert_eq!(
        std::fs::read(&site_cache_path).unwrap(),
        initial_cache_bytes
    );

    // 3. Login wall classifies cleanly as LoginWall without touching site-cache.
    *mode.lock().unwrap() = "login";
    *frame_url.lock().unwrap() = "https://portal.example.com/login";
    let login_err = fetch_target(
        &ctx,
        FetchTarget::AttachCdp {
            expected_origin: None,
        },
        &attach_opts,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            login_err,
            FetchError::Blocked {
                status: 0,
                reason: BlockReason::LoginWall,
                ..
            }
        ),
        "expected Blocked LoginWall, got {login_err:?}"
    );
    assert_eq!(
        std::fs::read(&site_cache_path).unwrap(),
        initial_cache_bytes
    );

    // 4. Selector timeout and origin mismatch both leave site-cache untouched.
    *mode.lock().unwrap() = "ok";
    *frame_url.lock().unwrap() = "https://portal.example.com/dashboard";
    let timeout_dir = TempStateDir::new();
    let timeout_cache_path = timeout_dir.write_file("site-cache.json", initial_cache_bytes);
    let timeout_ctx = cdp_ctx(
        &timeout_dir,
        cdp_page_url.clone(),
        Duration::from_millis(120),
    );
    let timeout_err = fetch_target(
        &timeout_ctx,
        FetchTarget::AttachCdp {
            expected_origin: None,
        },
        &FetchOptions {
            render: RenderMode::Cdp,
            wait_for_selector: Some(".never-appears".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(timeout_err, FetchError::Timeout { .. }),
        "got {timeout_err:?}"
    );
    assert_eq!(
        std::fs::read(&timeout_cache_path).unwrap(),
        initial_cache_bytes
    );
    assert_eq!(
        std::fs::read(&site_cache_path).unwrap(),
        initial_cache_bytes
    );

    *frame_url.lock().unwrap() = "https://other.example.com/dashboard";
    let mismatch = fetch_target(
        &ctx,
        FetchTarget::AttachCdp {
            expected_origin: Some("https://portal.example.com/".to_string()),
        },
        &attach_opts,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(mismatch, FetchError::Transport(_)),
        "got {mismatch:?}"
    );
    assert_eq!(
        std::fs::read(&site_cache_path).unwrap(),
        initial_cache_bytes
    );

    // 5. CLI integration: single-item `--json`, `--jsonl`, `--metadata-only`, and invalid flag rejections.
    *frame_url.lock().unwrap() = "https://portal.example.com/dashboard";
    let run_cli = |args: &[&str]| {
        PlebCmd::new(dir.path())
            .with_state_dir_flag()
            .args(args.iter().copied())
            .output_async()
    };

    let cli_json = run_cli(&[
        "--json",
        "fetch",
        "--no-daemon",
        "--render",
        "cdp",
        "--cdp-url",
        &cdp_page_url,
        "--no-navigate",
    ])
    .await;
    assert_eq!(
        cli_json.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&cli_json.stderr)
    );
    let parsed_json: Value = serde_json::from_slice(&cli_json.stdout).unwrap();
    assert_eq!(parsed_json["strategy"], "cdp_attach");
    assert_eq!(parsed_json["status_code"], 0);
    assert_eq!(parsed_json["ui_gates"][0]["kind"], "tablist");

    let cli_jsonl = run_cli(&[
        "fetch",
        "--no-daemon",
        "--render",
        "cdp",
        "--cdp-url",
        &cdp_page_url,
        "--no-navigate",
        "--jsonl",
    ])
    .await;
    assert_eq!(cli_jsonl.status.code(), Some(0));
    let jsonl_str = String::from_utf8(cli_jsonl.stdout).unwrap();
    assert_eq!(jsonl_str.lines().count(), 1);
    let parsed_jsonl: Value = serde_json::from_str(jsonl_str.trim()).unwrap();
    assert_eq!(parsed_jsonl["strategy"], "cdp_attach");
    assert_eq!(parsed_jsonl["status_code"], 0);

    let cli_meta = run_cli(&[
        "--json",
        "fetch",
        "--no-daemon",
        "--render",
        "cdp",
        "--cdp-url",
        &cdp_page_url,
        "--no-navigate",
        "--metadata-only",
    ])
    .await;
    assert_eq!(cli_meta.status.code(), Some(0));
    let parsed_meta: Value = serde_json::from_slice(&cli_meta.stdout).unwrap();
    assert!(parsed_meta.get("content").is_none());
    assert_eq!(parsed_meta["strategy"], "cdp_attach");
    assert_eq!(parsed_meta["status_code"], 0);
    assert_eq!(parsed_meta["ui_gates"][0]["kind"], "tablist");

    for bad_args in [
        &["fetch", "--no-daemon", "--no-navigate"][..],
        &[
            "fetch",
            "--no-daemon",
            "--proxy",
            "http://127.0.0.1:8888",
            "--render",
            "cdp",
            "--cdp-url",
            &cdp_page_url,
            "--no-navigate",
        ],
        &[
            "fetch",
            "--no-daemon",
            "--render",
            "cdp",
            "--cdp-url",
            &cdp_page_url,
            "--no-navigate",
            "--resources",
            "transcripts",
        ],
        &[
            "fetch",
            "--no-daemon",
            "--render",
            "cdp",
            "--cdp-url",
            &cdp_page_url,
            "--no-navigate",
            "https://portal.example.com/a",
            "https://portal.example.com/b",
        ],
        &[
            "fetch",
            "--no-daemon",
            "--render",
            "cdp",
            "--cdp-url",
            &cdp_page_url,
            "--no-navigate",
            "-",
        ],
    ] {
        let out = run_cli(bad_args).await;
        assert_eq!(
            out.status.code(),
            Some(6),
            "expected exit 6 for {bad_args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let _ = ResourcePolicy::Manifest;
}

#[tokio::test]
async fn cdp_reveal_scroll_xhr_datasets_and_fail_safe_guards() {
    use pleb::extract::{ExtractOptions, ResourceKind, RevealPolicy};

    let base_html = r#"<!doctype html><html><head><title>App</title></head><body><main><h1>App</h1><p>Initial body copy.</p></main></body></html>"#;
    let scrolled_html = r#"<!doctype html><html><head><title>App</title></head><body><main><h1>App</h1><p>Initial body copy.</p><p>Lazy scrolled content loaded.</p></main></body></html>"#;
    let challenge_html = r#"<!doctype html><html><head><title>Just a moment...</title></head><body><div id="cf-wrapper"><p>Checking your browser before accessing</p></div></body></html>"#;

    // 1. --reveal all --scroll 3: omits layout=off, runs Runtime.evaluate, re-reads post-scroll HTML,
    //    merges revealed panels, and indexes only safe same-origin GET 2xx JSON XHR payloads.
    let eval_seen = Arc::new(AtomicU64::new(0));
    let get_doc_calls = Arc::new(AtomicU64::new(0));
    let (eval_seen_c, get_doc_c) = (Arc::clone(&eval_seen), Arc::clone(&get_doc_calls));
    let h1: RpcHandler = Arc::new(move |id, method, sid, params, _| match method {
        "Page.navigate" => {
            let s = sid.as_deref();
            let mut out = vec![
                rpc_event(
                    s,
                    "Network.requestWillBeSent",
                    json!({ "requestId": "req-doc", "frameId": "main-frame", "type": "Document", "request": { "url": "https://app.example.com/dash", "method": "GET" } }),
                ),
                doc_response_event(
                    s,
                    "req-doc",
                    "main-frame",
                    "https://app.example.com/dash",
                    200,
                    "text/html",
                    json!({ "Content-Type": "text/html" }),
                ),
            ];
            for (req_id, kind, url, m, mime, len) in [
                (
                    "xhr-ok",
                    "XHR",
                    "https://app.example.com/api/v1/orders?limit=50",
                    "GET",
                    "application/vnd.api+json",
                    "420",
                ),
                (
                    "xhr-post",
                    "Fetch",
                    "https://app.example.com/api/mutate",
                    "POST",
                    "application/json",
                    "200",
                ),
                (
                    "xhr-ext",
                    "XHR",
                    "https://other.example.com/data.json",
                    "GET",
                    "application/json",
                    "200",
                ),
                (
                    "xhr-tok",
                    "XHR",
                    "https://app.example.com/api/s.json?token=secret",
                    "GET",
                    "application/json",
                    "200",
                ),
                (
                    "xhr-health",
                    "XHR",
                    "https://app.example.com/health",
                    "GET",
                    "application/json",
                    "20",
                ),
            ] {
                out.extend(xhr_events(s, req_id, kind, url, m, mime, len));
            }
            out.push(rpc_ok(
                id,
                sid,
                json!({ "frameId": "main-frame", "loaderId": "req-doc" }),
            ));
            out.push(rpc_event(
                s,
                "Page.loadEventFired",
                json!({ "timestamp": 1.0 }),
            ));
            out
        }
        "DOM.getDocument" => vec![rpc_ok(
            id,
            sid,
            json!({ "root": { "nodeId": get_doc_c.fetch_add(1, Ordering::Relaxed) + 1 } }),
        )],
        "DOM.getOuterHTML" => vec![rpc_ok(
            id,
            sid,
            json!({ "outerHTML": if params["nodeId"].as_i64().unwrap_or(1) > 1 { scrolled_html } else { base_html } }),
        )],
        "Runtime.evaluate" => {
            eval_seen_c.fetch_add(1, Ordering::Relaxed);
            assert!(params["expression"]
                .as_str()
                .unwrap_or("")
                .contains("__plebRevealAndScroll"));
            vec![rpc_ok(
                id,
                sid,
                json!({
                    "result": {
                        "type": "object",
                        "value": {
                            "revealed_panels": [{ "kind": "tab", "label": "Rust", "section_heading": "Install", "heading_level": 3, "html": "<div><p>cargo add sdk</p></div>" }],
                            "reveal_capped": false, "scroll_steps_performed": 3,
                            "navigated": false, "challenge_detected": false, "warning": null
                        }
                    }
                }),
            )]
        }
        _ => default_browser_rpc(id, method, sid, "tgt-m8", "sess-m8", "main-frame")
            .unwrap_or_else(|| method_not_found(id, sid)),
    });
    let (ws_url, _p, log1) = spawn_mock_cdp_server(h1).await;
    let dir1 = TempStateDir::new();
    let out = fetch_target(
        &cdp_ctx(
            &dir1,
            format!("{ws_url}/devtools/browser"),
            Duration::from_secs(10),
        ),
        FetchTarget::Navigate("https://app.example.com/dash".to_string()),
        &FetchOptions {
            render: RenderMode::Cdp,
            extract: ExtractOptions {
                reveal: RevealPolicy::All,
                ..Default::default()
            },
            scroll_steps: 3,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(eval_seen.load(Ordering::Relaxed), 1);
    assert!(log1.lock().unwrap().request_uris[0] == "/devtools/browser");
    assert!(out.content.contains("Lazy scrolled content loaded."));
    assert!(out.content.contains("### Tab: Rust"));
    assert!(out.content.contains("cargo add sdk"));
    let ds: Vec<_> = out
        .resources
        .iter()
        .filter(|r| r.kind == ResourceKind::Dataset)
        .collect();
    assert_eq!(ds.len(), 1, "expected only 1 safe dataset, got {ds:?}");
    assert_eq!(ds[0].url, "https://app.example.com/api/v1/orders?limit=50");
    assert_eq!(ds[0].section_heading.as_deref(), Some("Network XHR"));

    // 2. Challenge pre-flight runs BEFORE Runtime.evaluate (0 interactions).
    let ch_evals = Arc::new(AtomicU64::new(0));
    let ch_evals_c = Arc::clone(&ch_evals);
    let h2: RpcHandler = Arc::new(move |id, method, sid, _, _| match method {
        "Page.navigate" => nav_ok(
            id,
            sid,
            "main-frame",
            "req-doc",
            "https://cf.example.com/",
            403,
        ),
        "DOM.getOuterHTML" => vec![rpc_ok(id, sid, json!({ "outerHTML": challenge_html }))],
        "Runtime.evaluate" => {
            ch_evals_c.fetch_add(1, Ordering::Relaxed);
            vec![rpc_ok(id, sid, json!({ "result": { "value": {} } }))]
        }
        _ => default_browser_rpc(id, method, sid, "tgt-ch", "sess-ch", "main-frame")
            .unwrap_or_else(|| method_not_found(id, sid)),
    });
    let (ws_ch, _p, _) = spawn_mock_cdp_server(h2).await;
    let dir2 = TempStateDir::new();
    let err_ch = fetch_target(
        &cdp_ctx(
            &dir2,
            format!("{ws_ch}/devtools/browser"),
            Duration::from_secs(10),
        ),
        FetchTarget::Navigate("https://cf.example.com/".to_string()),
        &FetchOptions {
            render: RenderMode::Cdp,
            extract: ExtractOptions {
                reveal: RevealPolicy::All,
                ..Default::default()
            },
            scroll_steps: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err_ch, FetchError::Challenge { .. }));
    assert_eq!(err_ch.exit_code(), 2);
    assert_eq!(ch_evals.load(Ordering::Relaxed), 0);

    // 3. Navigation-abort discards post-nav panels and surfaces advisory warning.
    let h3: RpcHandler = Arc::new(move |id, method, sid, _, _| match method {
        "Page.navigate" => nav_ok(
            id,
            sid,
            "main-frame",
            "req-doc",
            "https://app.example.com/docs",
            200,
        ),
        "DOM.getOuterHTML" => vec![rpc_ok(id, sid, json!({ "outerHTML": base_html }))],
        "Runtime.evaluate" => vec![rpc_ok(
            id,
            sid,
            json!({
                "result": {
                    "type": "object",
                    "value": {
                        "revealed_panels": [{ "kind": "tab", "label": "Stale", "html": "<p>DISCARD_ME</p>" }],
                        "navigated": true, "challenge_detected": false, "scroll_steps_performed": 0,
                        "warning": "aborted --reveal because a tab control triggered page navigation"
                    }
                }
            }),
        )],
        _ => default_browser_rpc(id, method, sid, "tgt-nav", "sess-nav", "main-frame")
            .unwrap_or_else(|| method_not_found(id, sid)),
    });
    let (ws_nav, _p, _) = spawn_mock_cdp_server(h3).await;
    let dir3 = TempStateDir::new();
    let nav_out = fetch_target(
        &cdp_ctx(
            &dir3,
            format!("{ws_nav}/devtools/browser"),
            Duration::from_secs(10),
        ),
        FetchTarget::Navigate("https://app.example.com/docs".to_string()),
        &FetchOptions {
            render: RenderMode::Cdp,
            extract: ExtractOptions {
                reveal: RevealPolicy::Tabs,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(nav_out.content.contains("Initial body copy."));
    assert!(!nav_out.content.contains("DISCARD_ME"));
    assert!(nav_out
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("aborted --reveal")));

    // 4. Runtime.evaluate -32601 -> ProtocolMismatch -> CdpUnavailable.
    let h4: RpcHandler = Arc::new(move |id, method, sid, _, _| match method {
        "Page.navigate" => nav_ok(
            id,
            sid,
            "main-frame",
            "req-doc",
            "https://app.example.com/no-rt",
            200,
        ),
        "DOM.getOuterHTML" => vec![rpc_ok(id, sid, json!({ "outerHTML": base_html }))],
        _ => default_browser_rpc(id, method, sid, "tgt-32601", "sess-32601", "main-frame")
            .unwrap_or_else(|| vec![rpc_err(id, sid, -32601, "Runtime.evaluate not found")]),
    });
    let (ws_4, _p, _) = spawn_mock_cdp_server(h4).await;
    let dir4 = TempStateDir::new();
    let err_32601 = fetch_target(
        &cdp_ctx(
            &dir4,
            format!("{ws_4}/devtools/browser"),
            Duration::from_secs(10),
        ),
        FetchTarget::Navigate("https://app.example.com/no-rt".to_string()),
        &FetchOptions {
            render: RenderMode::Cdp,
            extract: ExtractOptions {
                reveal: RevealPolicy::Tabs,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err_32601, FetchError::CdpUnavailable(_)),
        "expected CdpUnavailable for -32601, got {err_32601:?}"
    );
}

#[tokio::test]
async fn cdp_authenticated_disposable_browser_context_seeding_child_blocking_and_teardown() {
    use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};

    let state_json = serde_json::json!({
        "cookies": [
            { "name": "host_sid", "value": "SECRET_HOST_1", "domain": "app.example.com", "path": "/", "expires": -1, "httpOnly": true, "secure": true, "sameSite": "Strict" },
            { "name": "dom_sid", "value": "SECRET_DOM_2", "domain": ".app.example.com", "path": "/docs", "expires": 1950000000, "httpOnly": false, "secure": true, "sameSite": "Lax" },
            { "name": "sibling_sid", "value": "SECRET_SIBLING_3", "domain": "other.app.example.com", "path": "/", "expires": -1, "httpOnly": true, "secure": true, "sameSite": "Lax" }
        ],
        "origins": [{ "origin": "https://app.example.com", "localStorage": [{ "name": "auth_theme", "value": "SECRET_LS_VAL" }] }]
    });
    let mk_ctx = |cdp_url: String, dir: &TempStateDir| {
        let pin = CookieDomainPin::parse("app.example.com").unwrap();
        let jar = PinnedCookieJar::from_json_bytes(&serde_json::to_vec(&state_json).unwrap(), pin)
            .unwrap();
        let mut cfg = test_runtime_config(dir.path());
        cfg.cdp_url = Some(cdp_url);
        cfg.timeout = Duration::from_secs(10);
        cfg.cdp_timeout = Duration::from_secs(10);
        pleb::context::AuthenticatedContext::new(cfg, jar, None)
    };
    let cdp_opts = FetchOptions {
        render: RenderMode::Cdp,
        ..Default::default()
    };
    let nav_url = "https://app.example.com/docs/intro";

    // 1. Page-level /devtools/page/<id> endpoint is rejected before connecting.
    let dir_page = TempStateDir::new();
    let err_page = fetch_target(
        &mk_ctx(
            "ws://127.0.0.1:9222/devtools/page/abc".to_string(),
            &dir_page,
        ),
        FetchTarget::Navigate(nav_url.into()),
        &cdp_opts,
    )
    .await
    .unwrap_err();
    assert!(matches!(err_page, FetchError::CdpUnavailable(_)));

    // 2. Full authenticated disposable BrowserContext happy path + child-target blocking + CSP injection.
    let auth_html = "<!doctype html><html><head><title>Auth Docs</title></head><body><main><h1>Authenticated Docs</h1><p>Disposable CDP context verified.</p></main></body></html>";
    let h_ok: RpcHandler = Arc::new(move |id, method, sid, _, _| match method {
        "Target.closeTarget" => vec![rpc_ok(id, sid, json!({ "success": true }))],
        "Page.navigate" => {
            let s = sid.as_deref();
            vec![
                rpc_event(
                    None,
                    "Target.attachedToTarget",
                    json!({ "sessionId": "child-popup-sess", "waitingForDebugger": true, "targetInfo": { "targetId": "child-popup-tgt", "browserContextId": "ctx-ephemeral-1" } }),
                ),
                rpc_event(
                    s,
                    "Fetch.requestPaused",
                    json!({ "requestId": "req-doc-resp", "frameId": "main-frame", "resourceType": "Document", "responseStatusCode": 200, "responseHeaders": [{ "name": "Content-Type", "value": "text/html" }], "request": { "url": nav_url } }),
                ),
                rpc_event(
                    s,
                    "Fetch.requestPaused",
                    json!({ "requestId": "req-third-party-img", "frameId": "main-frame", "resourceType": "Image", "request": { "url": "https://cdn.other.example.org/logo.png" } }),
                ),
                rpc_event(
                    s,
                    "Network.requestWillBeSent",
                    json!({ "requestId": "req-xhr", "frameId": "main-frame", "type": "XHR", "request": { "url": "https://app.example.com/api/me.json", "method": "GET" } }),
                ),
                rpc_event(
                    s,
                    "Network.responseReceived",
                    json!({ "requestId": "req-xhr", "frameId": "main-frame", "type": "XHR", "response": { "url": "https://app.example.com/api/me.json", "status": 200, "mimeType": "application/json", "encodedDataLength": 1024.0, "headers": { "Content-Type": "application/json" } } }),
                ),
                doc_response_event(
                    s,
                    "req-doc",
                    "main-frame",
                    nav_url,
                    200,
                    "text/html",
                    json!({ "Content-Type": "text/html" }),
                ),
                rpc_ok(
                    id,
                    sid,
                    json!({ "frameId": "main-frame", "loaderId": "req-doc" }),
                ),
                rpc_event(s, "Page.loadEventFired", json!({ "timestamp": 1.0 })),
            ]
        }
        "Runtime.evaluate" => vec![rpc_ok(
            id,
            sid,
            json!({ "result": { "type": "boolean", "value": true } }),
        )],
        "Kitesurf.getPageState" => vec![rpc_ok(id, sid, json!({ "seq": 1 }))],
        "DOM.getDocument" => vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 1 } }))],
        "DOM.getOuterHTML" => vec![rpc_ok(id, sid, json!({ "outerHTML": auth_html }))],
        "Fetch.getResponseBody" => vec![rpc_ok(
            id,
            sid,
            json!({ "body": auth_html, "base64Encoded": false }),
        )],
        _ => auth_ctx_reply(id, method, sid, 1).unwrap_or_else(|| vec![rpc_ok(id, sid, json!({}))]),
    });
    let (ws_ok, _p, log_ok) = spawn_mock_cdp_server(h_ok).await;
    let dir_ok = TempStateDir::new();
    let out = fetch_target(
        &mk_ctx(format!("{ws_ok}/devtools/browser"), &dir_ok),
        FetchTarget::Navigate(nav_url.into()),
        &FetchOptions {
            render: RenderMode::Cdp,
            resources: ResourcePolicy::Manifest,
            ..Default::default()
        },
    )
    .await
    .expect("authenticated disposable CDP render should succeed");
    wait_for_close_frame(&log_ok).await;

    assert!(out.content.contains("Authenticated Docs"));
    assert!(
        out.resources.is_empty(),
        "expected passive XHR datasets to be suppressed under auth, got {:?}",
        out.resources
    );

    let rpcs = log_ok.lock().unwrap().rpcs.clone();
    let methods: Vec<&str> = rpcs.iter().map(|r| r.method.as_str()).collect();
    assert_eq!(methods.first(), Some(&"Target.createBrowserContext"));
    assert_eq!(methods.last(), Some(&"Target.disposeBrowserContext"));

    let create_tgt = rpcs
        .iter()
        .find(|r| r.method == "Target.createTarget")
        .unwrap();
    assert_eq!(create_tgt.params["browserContextId"], "ctx-ephemeral-1");
    let info_idx = methods
        .iter()
        .position(|m| *m == "Target.getTargetInfo")
        .unwrap();
    let cookies_idx = methods
        .iter()
        .position(|m| *m == "Network.setCookies")
        .unwrap();
    assert!(info_idx < cookies_idx);

    let set_cookies = &rpcs[cookies_idx].params["cookies"].as_array().unwrap();
    assert_eq!(set_cookies.len(), 2);
    assert_eq!(set_cookies[0]["name"], "host_sid");
    assert!(set_cookies[0].get("domain").is_none());
    assert_eq!(set_cookies[0]["url"], "https://app.example.com/");
    assert!(set_cookies[0].get("expires").is_none());
    assert_eq!(set_cookies[0]["sameSite"], "Strict");
    assert_eq!(set_cookies[1]["name"], "dom_sid");
    assert_eq!(set_cookies[1]["domain"], ".app.example.com");
    assert!(set_cookies[1].get("expires").is_some());

    assert!(
        rpcs.iter()
            .any(|r| r.method == "Fetch.failRequest"
                && r.params["requestId"] == "req-third-party-img")
    );
    assert!(rpcs
        .iter()
        .any(|r| r.method == "Fetch.getResponseBody" && r.params["requestId"] == "req-doc-resp"));
    let fulfill_resp = rpcs
        .iter()
        .find(|r| r.method == "Fetch.fulfillRequest" && r.params["requestId"] == "req-doc-resp")
        .expect("expected Fetch.fulfillRequest on Document response pause");
    assert_eq!(fulfill_resp.params["responseCode"], 200);
    assert!(fulfill_resp.params["body"]
        .as_str()
        .is_some_and(|b| !b.is_empty()));
    let csp_hdr = fulfill_resp.params["responseHeaders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "Content-Security-Policy")
        .expect("expected injected Content-Security-Policy header");
    let csp_val = csp_hdr["value"].as_str().unwrap();
    assert!(csp_val.contains("connect-src https://app.example.com wss://app.example.com"));
    assert!(csp_val.contains("frame-src 'none'"));
    assert!(csp_val.contains("worker-src 'none'"));
    assert!(methods.contains(&"Page.addScriptToEvaluateOnNewDocument"));
    assert!(methods.contains(&"Page.removeScriptToEvaluateOnNewDocument"));
    assert!(rpcs
        .iter()
        .any(|r| r.method == "Target.closeTarget" && r.params["targetId"] == "child-popup-tgt"));
    assert!(!rpcs.iter().any(|r| r.method == "Target.detachFromTarget"));

    // 3. Mismatched browserContextId aborts BEFORE cookies and still disposes context.
    let h_mismatch: RpcHandler = Arc::new(|id, method, sid, _, _| match method {
        "Target.getTargetInfo" => vec![rpc_ok(
            id,
            sid,
            json!({ "targetInfo": { "targetId": "tgt-2", "browserContextId": "default-context-wrong" } }),
        )],
        _ => auth_ctx_reply(id, method, sid, 2).unwrap_or_else(|| vec![rpc_ok(id, sid, json!({}))]),
    });
    let (ws_mm, _p, log_mm) = spawn_mock_cdp_server(h_mismatch).await;
    let dir_mm = TempStateDir::new();
    let err_mm = fetch_target(
        &mk_ctx(format!("{ws_mm}/devtools/browser"), &dir_mm),
        FetchTarget::Navigate(nav_url.into()),
        &cdp_opts,
    )
    .await
    .unwrap_err();
    wait_for_close_frame(&log_mm).await;
    assert!(matches!(err_mm, FetchError::CdpUnavailable(_)));
    let mm_methods: Vec<String> = log_mm
        .lock()
        .unwrap()
        .rpcs
        .iter()
        .map(|r| r.method.clone())
        .collect();
    assert!(!mm_methods.iter().any(|m| m == "Network.setCookies"));
    assert_eq!(
        mm_methods.last().map(String::as_str),
        Some("Target.disposeBrowserContext")
    );

    // 4. Fetch.enable -32601 is terminal in authenticated CDP and still disposes context.
    let h_no_fetch: RpcHandler = Arc::new(|id, method, sid, _, _| match method {
        "Fetch.enable" => vec![rpc_err(id, sid, -32601, "Fetch.enable not supported")],
        _ => auth_ctx_reply(id, method, sid, 3).unwrap_or_else(|| vec![rpc_ok(id, sid, json!({}))]),
    });
    let (ws_nf, _p, log_nf) = spawn_mock_cdp_server(h_no_fetch).await;
    let dir_nf = TempStateDir::new();
    let err_nf = fetch_target(
        &mk_ctx(format!("{ws_nf}/devtools/browser"), &dir_nf),
        FetchTarget::Navigate(nav_url.into()),
        &cdp_opts,
    )
    .await
    .unwrap_err();
    wait_for_close_frame(&log_nf).await;
    assert!(matches!(err_nf, FetchError::CdpUnavailable(_)));
    let nf_methods: Vec<String> = log_nf
        .lock()
        .unwrap()
        .rpcs
        .iter()
        .map(|r| r.method.clone())
        .collect();
    assert!(!nf_methods.iter().any(|m| m == "Network.setCookies"));
    assert_eq!(
        nf_methods.last().map(String::as_str),
        Some("Target.disposeBrowserContext")
    );

    // 5. Target.closeTarget returning {"success": false} fails loudly and still disposes context.
    let h_close_fail: RpcHandler = Arc::new(|id, method, sid, _, _| match method {
        "Target.closeTarget" => vec![rpc_ok(id, sid, json!({ "success": false }))],
        "Page.navigate" => vec![
            rpc_event(
                None,
                "Target.attachedToTarget",
                json!({ "sessionId": "child-sess-4", "waitingForDebugger": true, "targetInfo": { "targetId": "child-tgt-4", "browserContextId": "ctx-ephemeral-4" } }),
            ),
            rpc_ok(id, sid, json!({ "frameId": "main-frame" })),
            rpc_event(
                sid.as_deref(),
                "Page.loadEventFired",
                json!({ "timestamp": 1.0 }),
            ),
        ],
        _ => auth_ctx_reply(id, method, sid, 4).unwrap_or_else(|| vec![rpc_ok(id, sid, json!({}))]),
    });
    let (ws_cf, _p, log_cf) = spawn_mock_cdp_server(h_close_fail).await;
    let dir_cf = TempStateDir::new();
    let err_cf = fetch_target(
        &mk_ctx(format!("{ws_cf}/devtools/browser"), &dir_cf),
        FetchTarget::Navigate(nav_url.into()),
        &cdp_opts,
    )
    .await
    .unwrap_err();
    wait_for_close_frame(&log_cf).await;
    assert!(matches!(err_cf, FetchError::CdpUnavailable(_)));
    let cf_methods: Vec<String> = log_cf
        .lock()
        .unwrap()
        .rpcs
        .iter()
        .map(|r| r.method.clone())
        .collect();
    assert_eq!(
        cf_methods.last().map(String::as_str),
        Some("Target.disposeBrowserContext")
    );

    // 6. Target.disposeBrowserContext RPC failure must fail loudly (no silent leak).
    let h_dispose_fail: RpcHandler = Arc::new(move |id, method, sid, _, _| match method {
        "Target.disposeBrowserContext" => {
            vec![rpc_err(id, sid, -32000, "Failed to dispose context")]
        }
        "Page.navigate" => nav_ok(id, sid, "main-frame", "req-5", nav_url, 200),
        "Runtime.evaluate" => vec![rpc_ok(
            id,
            sid,
            json!({ "result": { "type": "boolean", "value": true } }),
        )],
        "DOM.getDocument" => vec![rpc_ok(id, sid, json!({ "root": { "nodeId": 1 } }))],
        "DOM.getOuterHTML" => vec![rpc_ok(
            id,
            sid,
            json!({ "outerHTML": "<html><body><main>Ok</main></body></html>" }),
        )],
        _ => auth_ctx_reply(id, method, sid, 5).unwrap_or_else(|| vec![rpc_ok(id, sid, json!({}))]),
    });
    let (ws_df, _p, log_df) = spawn_mock_cdp_server(h_dispose_fail).await;
    let dir_df = TempStateDir::new();
    let err_df = fetch_target(
        &mk_ctx(format!("{ws_df}/devtools/browser"), &dir_df),
        FetchTarget::Navigate(nav_url.into()),
        &cdp_opts,
    )
    .await
    .unwrap_err();
    wait_for_close_frame(&log_df).await;
    assert!(matches!(err_df, FetchError::CdpUnavailable(_)));
}

#[tokio::test]
async fn mcp_cancellation_closes_the_owned_cdp_target_even_on_immediate_eof() {
    let state = TempStateDir::new();
    let navigating = Arc::new(tokio::sync::Notify::new());
    let started = Arc::clone(&navigating);
    let fallback = basic_handler(String::new());
    let (base, _, log) = spawn_mock_cdp_server(Arc::new(move |id, method, sid, params, log| {
        if method == "Page.navigate" {
            started.notify_one();
            return vec![];
        }
        fallback(id, method, sid, params, log)
    }))
    .await;
    let ctx = cdp_ctx(
        &state,
        format!("{base}/devtools/browser"),
        Duration::from_secs(5),
    );
    let (mut input, requests) = tokio::io::duplex(2048);
    let (replies, mut output) = tokio::io::duplex(2048);
    let server = tokio::spawn(pleb::mcp::serve_io(
        Arc::new(ctx),
        tokio::io::BufReader::new(requests),
        replies,
    ));
    let fetch = mcp_tool_call(
        1,
        "pleb_fetch",
        json!({ "render": "cdp", "url": "https://example.com/" }),
    );
    input
        .write_all(format!("{fetch}\n").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), navigating.notified())
        .await
        .expect("CDP navigation");
    let cancel = jsonrpc_notification("notifications/cancelled", json!({ "requestId": 1 }));
    input
        .write_all(format!("{cancel}\n").as_bytes())
        .await
        .unwrap();
    input.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let mut rest = String::new();
    output.read_to_string(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "{rest}");
    let log = log.lock().unwrap();
    let closed: Vec<_> = log
        .rpcs
        .iter()
        .filter(|rpc| rpc.method == "Target.closeTarget")
        .collect();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].params["targetId"], "tgt-1");
}

#[tokio::test]
async fn cdp_page_endpoint_serializes_concurrent_renders_without_interleaving() {
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (active_bg, max_active_bg) = (Arc::clone(&active), Arc::clone(&max_active));

    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (active_c, max_c) = (Arc::clone(&active_bg), Arc::clone(&max_active_bg));
            tokio::spawn(async move {
                let Ok(mut ws) = accept_server_with_headers(stream, |_, _| Ok(())).await else {
                    return;
                };
                let (mut cur_url, mut entered) = (String::new(), false);
                while let Ok(Some(msg)) = ws.recv().await {
                    let Message::Text(text) = msg else {
                        if matches!(msg, Message::Close) {
                            let _ = ws.send(Message::Close).await;
                            break;
                        }
                        continue;
                    };
                    let Ok(val) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    let id = val["id"].as_i64().unwrap_or(0);
                    let method = val["method"].as_str().unwrap_or("");
                    let page_html = || {
                        let label = if cur_url.contains("page-a") {
                            "Page-A-Body"
                        } else {
                            "Page-B-Body"
                        };
                        format!("<html><body><h1>{label}</h1></body></html>")
                    };
                    let replies = match method {
                        "Page.getFrameTree" => {
                            entered = true;
                            let prev = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                            max_c.fetch_max(prev, Ordering::SeqCst);
                            frame_tree_reply(
                                id,
                                &None,
                                json!({ "id": "main", "url": "about:blank" }),
                            )
                        }
                        "Page.navigate" => {
                            cur_url = val["params"]["url"].as_str().unwrap_or("").to_string();
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            vec![
                                doc_response_event(
                                    None,
                                    "req-1",
                                    "main",
                                    &cur_url,
                                    200,
                                    "text/html",
                                    json!({ "content-type": "text/html" }),
                                ),
                                rpc_event(
                                    None,
                                    "Page.frameNavigated",
                                    json!({ "frame": { "id": "main", "url": cur_url } }),
                                ),
                                rpc_ok(id, &None, json!({ "frameId": "main" })),
                                rpc_event(None, "Page.loadEventFired", json!({})),
                            ]
                        }
                        "DOM.getDocument" => {
                            vec![rpc_ok(id, &None, json!({ "root": { "nodeId": 7 } }))]
                        }
                        "DOM.getOuterHTML" => {
                            vec![rpc_ok(id, &None, json!({ "outerHTML": page_html() }))]
                        }
                        "Runtime.evaluate" => {
                            let expr = val["params"]["expression"].as_str().unwrap_or("");
                            let value = if expr.contains("outerHTML") {
                                json!(page_html())
                            } else if expr.contains("readyState") {
                                json!("complete")
                            } else if expr.contains("location.href") {
                                json!(cur_url)
                            } else {
                                json!(true)
                            };
                            vec![rpc_ok(
                                id,
                                &None,
                                json!({ "result": { "type": "string", "value": value } }),
                            )]
                        }
                        _ => vec![rpc_ok(id, &None, json!({}))],
                    };
                    for out in replies {
                        let _ = ws.send(out).await;
                    }
                }
                if entered {
                    active_c.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }
    });

    let dir = TempStateDir::new();
    let renderer = CdpRenderer::new(
        format!("ws://127.0.0.1:{port}/devtools/page/1"),
        dir.path().to_path_buf(),
        None,
    );
    let opts = CdpRenderOptions {
        allow_local_targets: true,
        ..Default::default()
    };
    let (res1, res2) = tokio::join!(
        renderer.render("http://127.0.0.1:9/page-a", &opts, Duration::from_secs(5)),
        renderer.render("http://127.0.0.1:9/page-b", &opts, Duration::from_secs(5)),
    );
    let (res1, res2) = (res1.unwrap(), res2.unwrap());
    assert_eq!(
        max_active.load(Ordering::SeqCst),
        1,
        "/devtools/page/1 renders must execute strictly serially"
    );
    assert!(res1.html.contains("Page-A-Body") && !res1.html.contains("Page-B-Body"));
    assert!(res2.html.contains("Page-B-Body") && !res2.html.contains("Page-A-Body"));
    assert!(res1.final_url.contains("page-a"));
    assert!(res2.final_url.contains("page-b"));
    server.abort();
}

#[tokio::test]
async fn timed_out_cdp_create_recovers_only_the_correlated_target() {
    let dir = TempStateDir::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/devtools/browser", listener.local_addr().unwrap());
    let timeout = Duration::from_millis(350);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_server_with_headers(stream, |_, _| Ok(()))
            .await
            .unwrap();
        let mut closed = Vec::new();
        while let Ok(Some(Message::Text(text))) = ws.recv().await {
            let call: Value = serde_json::from_str(&text).unwrap();
            let id = call["id"].as_i64().unwrap();
            match call["method"].as_str().unwrap() {
                "Target.createBrowserContext" => {
                    ws.send(rpc_err(id, &None, -32601, "unsupported"))
                        .await
                        .unwrap();
                }
                "Target.createTarget" => {
                    tokio::time::sleep(timeout + Duration::from_millis(20)).await;
                    // A notification and a reply to a different call cannot
                    // establish ownership of the user's existing tab.
                    let events = [
                        rpc_event(
                            None,
                            "Target.targetCreated",
                            json!({"targetInfo":{"targetId":"user-tab"}}),
                        ),
                        rpc_ok(id + 50, &None, json!({"targetId":"other-tab"})),
                        rpc_ok(id, &None, json!({"targetId":"owned-tab"})),
                    ];
                    for event in events {
                        ws.send(event).await.unwrap();
                    }
                }
                "Target.closeTarget" => {
                    closed.push(call["params"]["targetId"].clone());
                    ws.send(rpc_ok(id, &None, json!({"success":true})))
                        .await
                        .unwrap();
                }
                other => panic!("unexpected CDP command {other}"),
            }
        }
        closed
    });
    let renderer = CdpRenderer::new(endpoint, dir.path().to_path_buf(), None);
    let err = renderer
        .render(
            "https://example.com/",
            &CdpRenderOptions::default(),
            timeout,
        )
        .await
        .unwrap_err();
    assert_eq!(
        transport_error_kind(&err),
        Some(TransportErrorKind::Timeout)
    );
    let closed = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(closed, vec![json!("owned-tab")]);
}
