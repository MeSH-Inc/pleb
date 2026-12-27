//! Controlled, finite queues only. Nothing here schedules production traffic.
use crate::common::{test_runtime_config, MockHttpResponse, MockHttpServer, TempStateDir};
use pleb::context::RuntimeContext;
use pleb::crawl::{crawl, CrawlOptions};
use pleb::extract::OutputFormat;
use pleb::fetch::{fetch_batch, fetch_document, BatchFetchOptions, BatchItemResult, FetchOptions};
use pleb::policy::{RenderMode, SourceMode};
use pleb::transport::ProxyPolicy;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

const PAGE_BYTES: usize = 192;
const PREFIX_PAGES: usize = 3;

fn content(id: usize) -> String {
    format!("{id:05} {}", "q".repeat(PAGE_BYTES - 6))
}

fn context(state: &TempStateDir) -> Arc<RuntimeContext> {
    let mut config = test_runtime_config(state.path());
    config.proxy = ProxyPolicy::Direct;
    config.no_history = true;
    Arc::new(RuntimeContext::new(config).unwrap())
}

fn options() -> FetchOptions {
    let mut options = FetchOptions {
        render: RenderMode::Cronet,
        source: SourceMode::Literal,
        no_cache: true,
        respect_robots: false,
        ..Default::default()
    };
    options.extract.format = OutputFormat::Text;
    options
}

#[derive(Default)]
struct Trace {
    clock: Option<Instant>,
    first_fast: Option<u128>,
    dispatches: Vec<usize>,
    active: [usize; 2],
    peak: [usize; 2],
}

async fn origin(index: usize, wave: bool, trace: Arc<Mutex<Trace>>) -> MockHttpServer {
    MockHttpServer::spawn(move |request| {
        if request.path == "/warm" {
            return MockHttpResponse::ok("text/plain", "Warm connection");
        }
        let id: usize = request.path[1..].parse().unwrap();
        let trace = trace.clone();
        {
            let mut t = trace.lock().unwrap();
            if index == 1 && t.first_fast.is_none() {
                t.first_fast = Some(t.clock.unwrap().elapsed().as_micros());
            }
            t.dispatches.push(id);
            t.active[index] += 1;
            t.peak[index] = t.peak[index].max(t.active[index]);
        }
        let ms = if wave && id == 0 {
            28
        } else if index == 0 {
            10
        } else {
            1
        };
        let response = if id == 1 {
            MockHttpResponse::not_found()
        } else {
            MockHttpResponse::ok("text/plain", content(id))
        };
        response
            .delay(Duration::from_millis(ms))
            .after_write(move |_| {
                trace.lock().unwrap().active[index] -= 1;
            })
    })
    .await
}

fn verify(id: usize, item: BatchItemResult) -> Option<String> {
    match item {
        BatchItemResult::Success(page) => {
            let bytes = page.content.unwrap();
            assert_eq!(bytes, content(id));
            assert_ne!(id, 1);
            Some(bytes)
        }
        BatchItemResult::Failure(error) => {
            assert_eq!(id, 1, "unexpected response {error:?}");
            None
        }
    }
}

// Compare identical public fetches. The wave candidate launches only one
// window ahead of its unresolved prefix. Never skip a slow earlier result.
async fn wave(
    ctx: Arc<RuntimeContext>,
    urls: Vec<String>,
    cutoff: bool,
    budget: usize,
) -> (String, usize, usize) {
    let mut jobs = JoinSet::new();
    let mut waiting = BTreeMap::new();
    let mut output = String::new();
    let (mut next, mut committed, mut peak) = (0, 0, 0);
    loop {
        while jobs.len() < 4 && next < urls.len() && (!cutoff || next - committed < 4) {
            let (id, url, ctx) = (next, urls[next].clone(), ctx.clone());
            jobs.spawn(async move {
                let item = fetch_document(&ctx, &url, &options()).await;
                (id, BatchItemResult::from_result(&url, item, false))
            });
            next += 1;
        }
        let Some(result) = jobs.join_next().await else {
            break;
        };
        let (id, item) = result.unwrap();
        waiting.insert(id, verify(id, item));
        peak = peak.max(waiting.len());
        if cutoff || (jobs.is_empty() && next == urls.len()) {
            while let Some(item) = waiting.remove(&committed) {
                committed += 1;
                if let Some(text) = item {
                    output.push_str(&text);
                    if output.len() == budget {
                        jobs.shutdown().await;
                        return (output, next, peak);
                    }
                }
            }
        }
    }
    (output, next, peak)
}

async fn ready(
    ctx: Arc<RuntimeContext>,
    urls: Vec<String>,
    origins: &[usize],
    width: usize,
) -> Vec<(usize, BatchItemResult)> {
    let mut queues = [VecDeque::new(), VecDeque::new()];
    for (id, url) in urls.into_iter().enumerate() {
        queues[origins[id]].push_back((id, url));
    }
    let mut active = [0usize; 2];
    let mut jobs = JoinSet::new();
    let mut output = Vec::new();
    let mut cursor = 0;
    loop {
        while jobs.len() < width {
            let Some(bucket) = [cursor, 1 - cursor]
                .into_iter()
                .find(|&n| active[n] < 2 && !queues[n].is_empty())
            else {
                break;
            };
            cursor = 1 - bucket;
            let (id, url) = queues[bucket].pop_front().unwrap();
            active[bucket] += 1;
            let ctx = ctx.clone();
            jobs.spawn(async move {
                let item = fetch_document(&ctx, &url, &options()).await;
                (bucket, id, BatchItemResult::from_result(&url, item, false))
            });
        }
        let Some(done) = jobs.join_next().await else {
            break;
        };
        let (origin, id, item) = done.unwrap();
        active[origin] -= 1;
        output.push((id, item));
    }
    output
}

pub(crate) async fn trial(mode: &str, pattern: &str, width: usize, count: usize) -> Value {
    let state = TempStateDir::new();
    let ctx = context(&state);
    let trace = Arc::new(Mutex::new(Trace::default()));
    let wave_mode = matches!(mode, "full" | "cutoff");
    let servers = [
        origin(0, wave_mode, trace.clone()).await,
        origin(1, wave_mode, trace.clone()).await,
    ];
    let origins: Vec<_> = (0..count)
        .map(|i| match pattern {
            "grouped" => usize::from(i >= count / 2),
            "alternating" => i % 2,
            "tight" | "all" => 0,
            _ => panic!("unknown pattern"),
        })
        .collect();
    let urls = origins
        .iter()
        .enumerate()
        .map(|(id, &n)| servers[n].url(&format!("/{id}")))
        .collect();
    for server in &servers {
        fetch_document(&ctx, &server.url("/warm"), &options())
            .await
            .unwrap();
    }
    let start = Instant::now();
    trace.lock().unwrap().clock = Some(start);
    let expected = if pattern == "tight" {
        PREFIX_PAGES
    } else {
        count - 1
    };
    let (result, launched, peak_waiting) = if wave_mode {
        let (text, launched, peak) = wave(ctx, urls, mode == "cutoff", expected * PAGE_BYTES).await;
        (text, launched, Some(peak))
    } else {
        let mut items = match mode {
            "batch" => {
                fetch_batch(
                    ctx,
                    urls,
                    BatchFetchOptions {
                        concurrency: width,
                        fetch: options(),
                        metadata_only: false,
                    },
                    |_, _| {},
                )
                .await
            }
            "ready" => ready(ctx, urls, &origins, width).await,
            _ => panic!("unknown scheduler"),
        };
        items.sort_by_key(|pair| pair.0);
        assert_eq!(items.len(), count);
        let text = items
            .into_iter()
            .enumerate()
            .filter_map(|(slot, (id, item))| {
                assert_eq!(slot, id);
                verify(id, item)
            })
            .collect::<String>();
        (text, count, None)
    };
    let elapsed_us = start.elapsed().as_micros();
    let oracle: String = (0..count)
        .filter(|id| *id != 1)
        .take(expected)
        .map(content)
        .collect();
    assert_eq!(result, oracle, "output changed in {mode}/{pattern}");
    // Caller cancellation may precede native callback retirement. Observe it
    // independently, outside latency, before inspecting the final counters.
    tokio::time::timeout(Duration::from_secs(2), async {
        while trace.lock().unwrap().active != [0, 0] {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let t = trace.lock().unwrap();
    assert!(t.peak.iter().all(|n| *n <= 2));
    assert!(t.dispatches.len() <= launched);
    if mode != "cutoff" || pattern == "all" {
        assert_eq!(t.dispatches.len(), count);
    }
    json!({
        "elapsed_us": elapsed_us, "drained_us":start.elapsed().as_micros(),
        "jobs":count, "width":width, "launched":launched,
        "requests":t.dispatches.len(), "peak_origin":t.peak, "peak_waiting":peak_waiting,
        "first_fast_us": t.first_fast, "pages":expected, "failed":1,
        "output_sha256":pleb::sha256_hex(result.as_bytes())
    })
}

pub(crate) async fn production_crawl() -> Value {
    let state = TempStateDir::new();
    let ctx = context(&state);
    let server = MockHttpServer::spawn(|request| {
        if request.path == "/" {
            let links = (0..8)
                .map(|n| format!("<a href='/p/{n}'>Record {n}</a>"))
                .collect::<String>();
            return MockHttpResponse::html(format!("<main><p>{}</p>{links}</main>", content(99)));
        }
        MockHttpResponse::ok("text/plain", content(request.path[3..].parse().unwrap()))
    })
    .await;
    let start = Instant::now();
    let report = crawl(
        &ctx,
        &server.url("/"),
        CrawlOptions {
            max_depth: 1,
            max_pages: 9,
            respect_robots: false,
            no_cache: true,
            max_output_bytes: Some(256),
            per_page_max_bytes: Some(128),
            source: SourceMode::Literal,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(report.output_bytes <= 256);
    assert_eq!(report.pages_attempted, server.hit_count());
    assert!(report.pages.len() >= 2);
    json!({"elapsed_us":start.elapsed().as_micros(), "pages":report.pages.len(),
        "requests":server.hit_count(), "output_bytes":report.output_bytes,
        "remaining_frontier":report.remaining_frontier})
}
