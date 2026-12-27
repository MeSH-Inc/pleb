//! Production path controls for traversal and batch scheduling.
mod common;

use common::{
    test_runtime_config, McpTestClient, MockHttpResponse as Reply, MockHttpServer, PlebCmd,
    TempStateDir,
};
use pleb::context::RuntimeContext;
use pleb::crawl::{crawl, CrawlOptions, TraversalStopReason};
use pleb::extract::OutputFormat;
use pleb::fetch::{
    fetch_batch, fetch_batch_stream_with_pending, BatchFetchOptions, BatchItemResult, BatchRequest,
    BatchRequestSource, FetchOptions,
};
use pleb::policy::{RenderMode, SourceMode};
use pleb::transport::ProxyPolicy;
use serde_json::{json, Value};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Notify, Semaphore};
use tokio::time::timeout;

fn context(state: &TempStateDir) -> Arc<RuntimeContext> {
    let mut config = test_runtime_config(state.path());
    config.proxy = ProxyPolicy::Direct;
    config.no_history = true;
    config.allow_local_mcp_batch_for_tests = true;
    Arc::new(RuntimeContext::new(config).unwrap())
}

fn traversal() -> CrawlOptions {
    CrawlOptions {
        max_depth: 2,
        max_pages: 16,
        respect_robots: false,
        no_cache: true,
        source: SourceMode::Literal,
        format: OutputFormat::Text,
        ..Default::default()
    }
}

fn batch() -> BatchFetchOptions {
    BatchFetchOptions {
        fetch: FetchOptions {
            render: RenderMode::Cronet,
            source: SourceMode::Literal,
            no_cache: true,
            respect_robots: false,
            ..Default::default()
        },
        concurrency: 4,
        metadata_only: false,
    }
}

#[tokio::test]
async fn crawl_stops_before_unreturnable_siblings_and_retains_the_frontier() {
    let state = TempStateDir::new();
    let ctx = context(&state);
    let server = MockHttpServer::spawn(|req| {
        if req.path == "/" {
            let links = (0..8)
                .map(|n| format!("<a href='/p{n}'>Record {n}</a>"))
                .collect::<String>();
            Reply::html(format!("<main><p>{}</p>{links}</main>", "a".repeat(400)))
        } else {
            Reply::ok("text/plain", format!("{} {}", req.path, "b".repeat(600)))
        }
    })
    .await;

    // Exercise the last complete slot, clipping inside a page, and a
    // residual too short to publish a useful excerpt.
    for (budget, pages, frontier) in [(512, 2, 7), (431, 2, 7), (300, 1, 8)] {
        server.reset_recorded();
        let result = crawl(
            &ctx,
            &server.url("/"),
            CrawlOptions {
                max_output_bytes: Some(budget),
                per_page_max_bytes: Some(256),
                ..traversal()
            },
        )
        .await
        .unwrap();
        assert_eq!(result.stop_reason, TraversalStopReason::OutputBudgetReached);
        assert_eq!(result.pages.len(), pages);
        assert_eq!(result.urls_discovered, 9);
        assert_eq!(result.remaining_frontier, frontier);
        assert_eq!(result.pages_attempted, 2);
        assert_eq!(server.hit_count(), 2);
        assert_eq!(server.hits_for("/p0"), 1);
        assert!(result.output_bytes <= budget);
        assert_eq!(
            result.output_bytes,
            result.pages.iter().map(|p| p.content.len()).sum::<usize>()
        );
        if pages == 2 {
            let page = &result.pages[1];
            assert_eq!(page.url, server.url("/p0"));
            assert!(page.truncated);
            assert_eq!(page.next_offset, Some(page.slice_origin.source_bytes));
            assert!(page.next_offset.is_some_and(|n| n > 0 && n <= budget - 256));
        }
    }

    server.reset_recorded();
    let all = crawl(&ctx, &server.url("/"), traversal()).await.unwrap();
    assert_eq!(all.stop_reason, TraversalStopReason::FrontierExhausted);
    assert_eq!(all.remaining_frontier, 0);
    assert_eq!(all.pages_attempted, 9);
    assert_eq!(server.hit_count(), 9);
    assert_eq!(all.pages.len(), 9);
    for (index, page) in all.pages.iter().skip(1).enumerate() {
        assert_eq!(page.url, server.url(&format!("/p{index}")));
        assert!(!page.truncated);
    }
}

#[tokio::test]
async fn slow_first_page_keeps_aliases_failures_and_next_depth_in_source_order() {
    let state = TempStateDir::new();
    let ctx = context(&state);
    // The second request has already failed by the time the first can finish.
    let failed = Arc::new(Notify::new());
    let server = MockHttpServer::spawn(move |req| match req.route() {
        "/" => Reply::html(
            "<main><p>Catalog</p>
            <a href='/slow#first'>First</a><a href='/slow#again'>Duplicate</a>
            <a href='/missing'>Broken</a><a href='/a'>Alias A</a>
            <a href='/b'>Alias B</a><a href='/tail'>Last</a></main>",
        ),
        "/slow" => Reply::html(
            "<main><p>First parent</p>
            <a href='/target'>Already resolved in this wave</a>
            <a href='/next'>Next</a><a href='/shared'>Shared</a>
            <a href='/first.pdf'>First PDF</a></main>",
        )
        .wait_for(failed.clone()),
        "/missing" => {
            let failed = failed.clone();
            Reply::not_found().after_write(move |_| failed.notify_one())
        }
        "/a" | "/b" => Reply::redirect("302 Found", "/target"),
        "/target" => Reply::html(
            "<main><p>Second parent</p>
            <a href='/shared#duplicate'>Repeated</a><a href='/later'>Later</a>
            <a href='/second.pdf'>Second PDF</a></main>",
        ),
        _ => Reply::ok("text/plain", format!("Fixture body for {}", req.path)),
    })
    .await;

    for limit in [Some(5), None] {
        server.reset_recorded();
        let result = crawl(
            &ctx,
            &server.url("/"),
            CrawlOptions {
                max_attempts: limit,
                ..traversal()
            },
        )
        .await
        .unwrap();
        let mut expected = vec!["/", "/slow", "/target"];
        if limit.is_some() {
            assert_eq!(result.stop_reason, TraversalStopReason::AttemptLimitReached);
            assert_eq!(result.remaining_frontier, 4);
            assert_eq!(result.pages_attempted, 5);
            assert_eq!(server.hits_for("/tail"), 0);
        } else {
            expected.extend(["/tail", "/next", "/shared", "/later"]);
            assert_eq!(result.stop_reason, TraversalStopReason::FrontierExhausted);
            assert_eq!(result.remaining_frontier, 0);
            assert_eq!(result.pages_attempted, 9);
            assert_eq!(server.hits_for("/shared"), 1);
        }
        assert_eq!(result.urls_discovered, 9);
        assert_eq!(
            result
                .pages
                .iter()
                .map(|p| p.url.clone())
                .collect::<Vec<_>>(),
            expected
                .iter()
                .map(|path| server.url(path))
                .collect::<Vec<_>>()
        );
        assert_eq!(result.pages[2].requested_url, Some(server.url("/a")));
        assert_eq!(
            result.pages[2].alias_urls,
            [server.url("/a"), server.url("/b")]
        );
        assert_eq!(result.failed_pages.len(), 1);
        assert_eq!(result.failed_pages[0].url, server.url("/missing"));
        assert_eq!(result.failed_pages[0].kind, "http_error");
        assert_eq!(server.hits_for("/slow"), 1);
        assert_eq!(server.hits_for("/target"), 2);
        assert_eq!(
            result
                .document_leaves
                .iter()
                .map(|l| l.url.clone())
                .collect::<Vec<_>>(),
            [server.url("/first.pdf"), server.url("/second.pdf")]
        );
    }
}

async fn blocked_origin(release: Arc<Semaphore>) -> MockHttpServer {
    MockHttpServer::spawn_async(move |req| {
        let release = release.clone();
        async move {
            if req.path == "/robots.txt" {
                return Reply::ok("text/plain", "User-agent: *\nAllow: /\n");
            }
            release.acquire().await.unwrap().forget();
            Reply::ok("text/plain", format!("slow-document{}", req.path))
        }
    })
    .await
}

#[tokio::test]
async fn cli_and_mcp_dispatch_another_origin_before_a_slow_prefix_finishes() {
    for mcp in [false, true] {
        let state = TempStateDir::new();
        let release = Arc::new(Semaphore::new(0));
        let slow = blocked_origin(release.clone()).await;
        // No slow response is possible until this server receives a request.
        let fast = MockHttpServer::spawn(move |req| {
            if req.path == "/robots.txt" {
                return Reply::ok("text/plain", "User-agent: *\nAllow: /\n");
            }
            release.add_permits(6);
            Reply::ok("text/plain", "fast-document")
        })
        .await;
        let mut urls = (0..6)
            .map(|i| slow.url(&format!("/{i}")))
            .collect::<Vec<_>>();
        urls.push(fast.url("/fast"));
        timeout(Duration::from_secs(4), async {
            if mcp {
                let mut client = McpTestClient::spawn_io(context(&state));
                let response = client
                    .call_tool(
                        1,
                        "pleb_fetch",
                        json!({
                            "urls": urls, "render": "cronet"
                        }),
                    )
                    .await;
                assert_eq!(response["result"]["isError"], false, "{response}");
                let mut text = response["result"]["content"][0]["text"].as_str().unwrap();
                for index in 0..6 {
                    text = text
                        .split_once(&format!("slow-document/{index}"))
                        .unwrap()
                        .1;
                }
                assert!(text.contains("fast-document"));
                client.shutdown().await.unwrap();
            } else {
                let out = PlebCmd::new(state.path())
                    .args([
                        "--json",
                        "fetch",
                        "--no-daemon",
                        "--no-web-bot-auth",
                        "--source",
                        "literal",
                        "--render",
                        "cronet",
                        "--concurrency",
                        "4",
                    ])
                    .args(&urls)
                    .output_async()
                    .await;
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let results: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(results.len(), urls.len());
                for (result, url) in results.iter().zip(&urls) {
                    assert_eq!(result["url"], *url);
                    assert_eq!(result["ok"], true);
                }
            }
        })
        .await
        .expect("a saturated origin prevented all other dispatch");
        assert_eq!(fast.hits_for("/fast"), 1);
        for i in 0..6 {
            assert_eq!(slow.hits_for(&format!("/{i}")), 1);
        }
    }
}

#[tokio::test]
async fn stream_limits_lookahead_counts_held_items_and_stops_on_sink_error() {
    let state = TempStateDir::new();
    let release = Arc::new(Semaphore::new(0));
    let slow = blocked_origin(release.clone()).await;
    let fast = MockHttpServer::spawn(|_| Reply::ok("text/plain", "fast-document")).await;
    let (sender, receiver) = mpsc::channel(64);
    for i in 0..64 {
        let url = if i == 5 {
            fast.url("/fast")
        } else {
            slow.url(&format!("/{i}"))
        };
        sender
            .try_send(Ok(BatchRequest {
                url,
                fetch: batch().fetch,
                metadata_only: false,
            }))
            .unwrap();
    }
    let mut calls = 0;
    let run = fetch_batch_stream_with_pending(
        context(&state),
        BatchRequestSource::Channel(receiver),
        4,
        |index, item, outstanding| {
            calls += 1;
            assert_eq!(index, 5);
            assert!(matches!(item, BatchItemResult::Success(_)));
            assert_eq!(outstanding, 63);
            // The producer is still open. Four workers and two widths of
            // lookahead must leave at least 52 of the 64 inputs unread.
            assert!(sender.capacity() <= 12);
            Err(io::ErrorKind::BrokenPipe.into())
        },
    );
    let error = timeout(Duration::from_secs(3), run)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(calls, 1);
    assert!(sender.is_closed());
    assert!(slow.hit_count() <= 2);
    release.add_permits(2);
}

#[tokio::test]
async fn redirects_and_direct_batch_items_share_the_delay_learned_by_crawl() {
    use pleb::evidence::{ops::capture_public_snapshot, McpAccess};
    use pleb::fetch::fetch_document;
    use std::time::Instant;

    let state = TempStateDir::new();
    let ctx = context(&state);
    let gate = Arc::new(Semaphore::new(0));
    let hold = gate.clone();
    let (entered, mut arrivals) = mpsc::unbounded_channel();
    let target = MockHttpServer::spawn_async(move |req| {
        let entered = entered.clone();
        let hold = hold.clone();
        async move {
            match req.route() {
                "/robots.txt" => {
                    Reply::ok("text/plain", "User-agent: *\nAllow: /\nCrawl-delay: 0.12\n")
                }
                "/learn" => Reply::ok("text/plain", "Learn this origin's delay."),
                _ => {
                    entered.send(Instant::now()).unwrap();
                    hold.acquire().await.unwrap().forget();
                    Reply::ok("text/plain", format!("Payload {}", req.path))
                }
            }
        }
    })
    .await;
    let base = target.base_url().to_owned();
    let redirect = MockHttpServer::spawn(move |req| {
        Reply::redirect("302 Found", &format!("{base}{}", req.path))
    })
    .await;
    crawl(
        &ctx,
        &target.url("/learn"),
        CrawlOptions {
            respect_robots: true,
            max_depth: 0,
            ..traversal()
        },
    )
    .await
    .unwrap();
    let urls: Vec<_> = (0..6)
        .map(|i| if i < 4 { &target } else { &redirect }.url(&format!("/{i}")))
        .collect();
    let direct = target.url("/direct");
    let saved = target.url("/saved");
    let collection = "mix".parse().unwrap();
    let options = batch().fetch;
    let observe = async {
        let mut times = Vec::new();
        for _ in 0..2 {
            times.push(
                timeout(Duration::from_secs(3), arrivals.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        // Keep both response bodies blocked past two more dispatch intervals.
        // No path may borrow a third slot, even through a redirect.
        assert!(timeout(Duration::from_millis(310), arrivals.recv())
            .await
            .is_err());
        gate.add_permits(8);
        for _ in 0..6 {
            times.push(
                timeout(Duration::from_secs(3), arrivals.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        times
    };
    let (result, page, snapshot, times) = tokio::join!(
        fetch_batch(ctx.clone(), urls.clone(), batch(), |_, _| {}),
        fetch_document(ctx.as_ref(), &direct, &options),
        capture_public_snapshot(&ctx, &collection, &saved, None, None, McpAccess::None),
        observe,
    );
    assert_eq!(page.unwrap().url, direct);
    snapshot.unwrap();
    assert_eq!(target.hits_for("/saved"), 1);
    assert_eq!(target.hits_for("/direct"), 1);
    assert_eq!(result.len(), 6);
    for (i, item) in result {
        let BatchItemResult::Success(page) = item else {
            panic!("failed {item:?}")
        };
        assert_eq!(page.url, urls[i]);
        assert_eq!(page.final_url, target.url(&format!("/{i}")));
    }
    // Allow for socket and scheduling jitter in the observed arrival times.
    for pair in times.windows(2) {
        assert!(
            pair[1].duration_since(pair[0]) >= Duration::from_millis(70),
            "{times:?}"
        );
    }
}

#[tokio::test]
async fn authenticated_batch_keeps_cookie_rotation_serial_in_input_order() {
    use pleb::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
    use pleb::context::AuthenticatedContext;

    let state = TempStateDir::new();
    let server = MockHttpServer::spawn(|req| match req.route() {
        "/first" => Reply::build(
            "200 OK",
            "text/plain",
            &[("Set-Cookie", "step=next; Path=/")],
            b"first",
        )
        .delay(Duration::from_millis(40)),
        "/second"
            if req
                .header("cookie")
                .is_some_and(|v| v.contains("step=next")) =>
        {
            Reply::ok("text/plain", "second")
        }
        _ => Reply::not_found(),
    })
    .await;
    let jar = PinnedCookieJar::from_json_bytes(
        br#"{"cookies":[{"name":"step","value":"first","domain":"localhost","path":"/","expires":-1,"httpOnly":true,"secure":false,"sameSite":"Lax"}]}"#,
        CookieDomainPin::parse("localhost").unwrap(),
    ).unwrap();
    let ctx = Arc::new(AuthenticatedContext::new(
        test_runtime_config(state.path()),
        jar,
        None,
    ));
    let base = server.localhost_url();
    let result = fetch_batch(
        ctx,
        vec![format!("{base}/first"), format!("{base}/second")],
        batch(),
        |_, _| {},
    )
    .await;
    assert_eq!(result.len(), 2);
    for (expected, (index, item)) in result.into_iter().enumerate() {
        assert_eq!(index, expected);
        assert!(matches!(item, BatchItemResult::Success(_)), "{item:?}");
    }
}
