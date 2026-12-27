use crate::common::{write_mock_cef_renderer, MockHttpResponse, MockHttpServer, TempStateDir};
use pleb::transport::{
    cef::{CefRenderOptions, CefRenderer},
    RequestHeaderOptions, TransportClient,
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn rust_public_only() -> Value {
    let server = MockHttpServer::spawn(|_| MockHttpResponse::ok("text/plain", "local")).await;
    let client = TransportClient::new_ephemeral_http1(None, TIMEOUT).unwrap();
    let result = client
        .get_with_request_options(
            &server.url("/blocked"),
            TIMEOUT,
            128,
            &RequestHeaderOptions {
                public_only: true,
                ..Default::default()
            },
        )
        .await;
    assert!(result.is_err());
    assert_eq!(server.hit_count(), 0);
    let positive = client.get(&server.url("/allowed")).await.unwrap();
    assert_eq!(positive.body, b"local");
    assert_eq!(server.hit_count(), 1);
    json!({"rust_public_loopback_requests":0,"rust_direct_loopback_requests":1})
}

async fn render(renderer: &CefRenderer, path: &str) -> (u32, usize) {
    // The repository fixture reads this string only. No browser is launched.
    let url = format!("http://127.0.0.1:1/{path}");
    let result = renderer
        .render(&url, &CefRenderOptions::default(), TIMEOUT)
        .await
        .unwrap();
    assert_eq!(result.final_url, url);
    let (pid, attempt) = result.html.split_once('/').unwrap();
    (pid.parse().unwrap(), attempt.parse().unwrap())
}

pub(crate) async fn renderer_lifecycle() -> Value {
    let slots = [TempStateDir::new(), TempStateDir::new()];
    let [a, b] = slots.each_ref().map(|state| {
        let exe = write_mock_cef_renderer(
            state.path(),
            "import os",
            Some("html = f'{os.getpid()}/{attempt}'.encode('ascii')"),
        );
        CefRenderer::new_direct(state.path().to_owned(), None, false)
            .with_renderer_executable(Some(exe))
    });
    let started = Instant::now();
    let (first, second) = tokio::join!(render(&a, "a"), render(&b, "b"));
    let cold_us = started.elapsed().as_micros();
    let start = Instant::now();
    let (warm_a, warm_b) = tokio::join!(render(&a, "aa"), render(&b, "bb"));
    let warm_us = start.elapsed().as_micros();
    a.shutdown_direct().await;
    let sibling = render(&b, "bbb").await;
    b.shutdown_direct().await;
    assert_ne!(first.0, second.0);
    assert_eq!(warm_a, (first.0, 2));
    assert_eq!(warm_b, (second.0, 2));
    assert_eq!(sibling, (second.0, 3));
    assert!(!a.has_live_process() && !b.has_live_process());
    json!({"cold_us":cold_us,"warm_us":warm_us,"slots":2,"sibling_retained":true,"live_after_shutdown":0})
}
