# Runtime controls for W5

## Questions and rules set before measurement

The five comparisons in [the qualification plan](73-architecture-and-qualification.md) use only generated inputs on local sockets and temporary private state. They evaluate options. They do not change runtime defaults.

A faster result is unusable if it changes which page supplies an answer, mixes up requests, exposes partial bytes as complete, bypasses a peer decision, exceeds an origin ceiling, or leaves owned work running. The tests check these requirements independently of timing. The comparison unit is a complete trial on the same inputs. Alternate order across repeats. Report elapsed time, peak resident memory, coverage, work started and fault outcomes independently. Do not rank different implementations by unmatched latency.

| Question | Fixed conditions | Comparison and limit |
| --- | --- | --- |
| Can a crawl stop once a contiguous discovery prefix fills its budget? | Four workers, one origin, fixed-size pages, deterministic order, bounded output, first result delayed | Compare two policies on the same public document fetch path. A production crawl anchors the observation. The candidate models one resolved wave, without duplicate final URLs or next-depth discovery. |
| Can origin-ready work avoid waiting behind a slow origin? | Same ordered URLs, two loopback origins, two active requests per origin, four or sixteen jobs, grouped and alternating input | Compare public batch with a scheduler using the same document fetcher. Retain original input indices. The finite list is known in advance. |
| Can a raw reply use less memory without making truncated data visible? | Same framed payload, private file sink, exact length check, flush before publication, abrupt mid-body EOF | Compare whole-body and chunked readers on Unix sockets. A daemon fetch is a separate control. A file can be published atomically. Standard output cannot retract a prefix. |
| How much work is avoided by connection reuse? | Same TLS fixture, validated loopback peer, verified hostname, no session resumption, same response bodies, request counts, concurrent clients and warming | Compare fresh and pooled HTTP/1.1 with HTTP/2 inside one Node control. Rust public egress must continue to reject loopback. The control cannot qualify a change in Rust pinning policy. |
| What is shared when renderer slots share one process? | Same logical slots, payloads, service time and crash while work is active | Observe the real renderer supervisor with the repository fixture. A separate process model compares one interpreter per slot with concurrent slots in a single interpreter. No native CEF or browser sandbox measurement is available from these controls. |

## Reproduction

The ordinary [test target](../tests/runtime_study.rs) checks identical discovery prefixes, input identity, local origin limits, complete publication and loopback refusal. Timing runs are opt-in. Use Python 3, Node with HTTP/2, OpenSSL and the locally provisioned Cronet artifact. The Node control generates a disposable test-only certificate, trusts only that certificate, pins the test name to loopback and deletes the temporary files.

```sh
(
  export PLEB_HOME="/tmp/pleb-t-$$-75" PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1
  mkdir -m 700 "$PLEB_HOME" || exit 1
  trap 'rmdir "$PLEB_HOME"' EXIT
  export RUNTIME_STUDY_OUTPUT="/tmp/pleb-w5-$$.json"
  ~/.local/bin/cargo test --locked --offline --features cronet --test runtime_study
  ~/.local/bin/cargo test --locked --offline --features cronet --test runtime_study -- \
    --ignored --exact controlled_runtime_matrix --nocapture
  python3 -I scripts/architecture-runtime/study.py report "$RUNTIME_STUDY_OUTPUT"
)
```

The collector creates the output exclusively. Omit `RUNTIME_STUDY_OUTPUT` for a console summary. Set `RUNTIME_STUDY_TRIALS` to an integer from 1 to 24 for repeated observations. Six trials balance the two-arm order and all six permutations of three transports. Set `RUNTIME_STUDY_LARGE=1` to evaluate waves of 64 jobs, batches of up to 128 jobs, a 32 MiB raw reply, 128 TLS requests and 16 renderer rounds. These remain local tests.

Each measured arm has a fresh process. The Rust and Node high-water marks include their local server. The renderer model instead sums the high-water marks of its worker interpreters. That sum can double-count shared pages. It is not simultaneous unique memory. The separate real daemon and renderer controls report client process RSS only. Avoid comparing these measures across studies.

## Recorded run

[Raw paired observations](../scripts/architecture-runtime/mac-arm64.json) cover 12 workloads in six rounds, with 156 isolated measurements and five separate controls on Darwin 25.6.0 arm64. The Rust test profile used Cronet on the bf52892 checkout plus this study harness. Node v24.22.1 and Python 3.14.11 provided the independent controls. Every paired output digest matched. The fixture checks input identity and bytes before comparing digests.

All times below are milliseconds. Each displayed level is a median. A difference is the median of the six paired differences, followed by their observed range where shown. Subtract the earlier arm from the later one. Six local observations do not estimate deployment tails, statistical significance or performance on other networks.

### Crawl cutoff

The real [crawl](../src/crawl.rs) made nine requests to return two pages under a 256-byte output budget. Seven frontier items remained. The [matched policy experiment](../scripts/architecture-runtime/schedule.rs) uses 12 already-discovered URLs on one origin. Four tasks share the normal two-request origin limit. The first fixture sleeps 28 ms and later ones 10 ms. A 404 in position two supplies an early failure. The committed prefix includes only successful 192-byte documents. Each arm warms the same two origins before timing. The real crawl separately includes seed parsing, discovery and politeness spacing.

| Budget | Full wave | Ordered cutoff | Paired change and range | Requests received, full / cutoff | Peak waiting results, full / cutoff |
| --- | ---: | ---: | ---: | --- | --- |
| Three pages | 93.68 | 39.34 | −53.16 [−56.60, −52.15] | 12 / 5–6 | 12 / 3 |
| All eleven successes | 94.93 | 96.04 | +0.58 [−4.80, +8.72] | 12 / 12 | 12 / 3 |

The bounded candidate looks ahead up to four items past its unresolved prefix. It launched seven tasks in every tight run. Some tasks were cancelled before a request arrived. A median 51.61 ms elapsed until the fixture had no active handlers, including work still retiring after output was ready. Both policies peaked near 23 MiB RSS. The tighter budget warrants a production prototype. Next test redirect aliases, duplicate targets, failed prefixes, output clipping inside a page and next-depth ordering. A server becoming idle cannot prove that all native callbacks have exited.

### Origin-ready queues

The public [batch implementation](../src/fetch/batch.rs) consumes the input in order. The candidate admits up to two jobs per origin, rotates between two queues and restores input indices. Both use the real document fetcher, warm both origins and return every success or failure. Half the URLs have 10 ms service time and half 1 ms. Grouped input sends the slow half first. Fast arrival measures the first request received by the fast origin.

| Jobs / worker limit | Order | First fast arrival, batch / ready | Total, batch / ready | Paired total change and range |
| --- | --- | ---: | ---: | ---: |
| 12 / 4 | Grouped | 28.29 / 0.56 | 40.18 / 40.50 | +0.29 [−1.10, +4.96] |
| 12 / 4 | Alternating | 0.57 / 0.49 | 40.15 / 39.68 | +0.06 [−1.67, +1.30] |
| 48 / 16 | Grouped | 68.64 / 0.57 | 159.79 / 160.46 | +2.36 [−4.20, +11.69] |
| 48 / 16 | Alternating | 1.56 / 0.70 | 159.58 / 161.48 | +3.13 [−4.06, +3.65] |

No origin exceeded two active fixture requests. In the grouped 48-job case, median peak RSS was 24,936 KiB for batch and 23,944 KiB for ready queues. The observed improvement concerns time to first work for another origin. Overall completion remained tied to the slow origin. Before adapting the streaming scheduler, bound lookahead and check input backpressure, authentication serialization, redirects and learned delays.

### Raw replies

A warmed real daemon returned an intact 1 MiB body in 3.19 ms and stopped. That observation uses the existing buffered daemon. The [Unix socket comparison](../scripts/architecture-runtime/replies.rs) isolates a file receiver with the same source bytes, length prefix, blocking I/O, private temporary sink, sync and rename in both arms. A complete file is checked against the writer's digest after publication. The bounded reader takes the whole allowed frame. The chunked reader takes at most 64 KiB.

| Reply | Buffered / chunked time | Paired change and range | Buffered / chunked peak RSS, KiB |
| --- | ---: | ---: | ---: |
| 1 MiB | 9.87 / 9.65 | +0.14 [−1.05, +1.28] | 10,056 / 9,088 |
| 8 MiB | 23.31 / 22.09 | +0.60 [−5.44, +64.67] | 17,232 / 9,120 |

Both readers accepted empty frames. All six interrupted frames and both oversized declarations failed before publication. The 8 MiB chunked arm included a 95.21 ms run. The memory reduction is clear for this file sink, while a general latency improvement is unsupported. The daemon would still need a bounded upstream transport and a versioned failure contract, including what a stdout consumer can observe after partial delivery.

### Fresh connections, reuse and HTTP/2

The [Node TLS control](../scripts/architecture-runtime/network.mjs) serves 16 requests of 16 KiB each with a 2 ms fixture delay on TLS 1.3. Each arm starts with a cold warm-up group of the same width as the measured requests. It uses one local address and one TLS policy throughout, checks peer and content, disables session resumption, rejects a revoked grant before another request, and rejects a deliberately altered response. The observed session-resumption count was zero. Each fresh arm issued 16 additional handshakes after warming. Both reuse arms issued zero.

| Width | Fresh HTTP/1.1 | Pooled HTTP/1.1 | HTTP/2 | Pooled minus fresh, paired | HTTP/2 minus pooled, paired |
| --- | ---: | ---: | ---: | ---: | ---: |
| One | 62.28 | 45.85 | 45.59 | −15.87 [−20.43, −13.73] | −0.63 [−2.57, +1.88] |
| Two | 36.75 | 24.70 | 24.74 | −11.97 [−15.00, −11.16] | +0.13 [−0.96, +0.85] |

Node process peaks were approximately 63–64 MiB. Pooling reduced measured time in every pair. HTTP/2 beat pooled HTTP/1.1 in four of six serial pairs and two of six concurrent pairs. Rust public-only HTTP/1.1 rejected the loopback address before any request. A direct Rust control reached the same listener once. Matched Rust pinned reuse and HTTP/2 remain unmeasured. A candidate must revalidate each peer, bind the pool key to all route and trust inputs, and exercise changed addresses, redirects and stale sockets without replaying a metered operation.

### Renderer process ownership

The [real renderer supervisor](../scripts/architecture-runtime/controls.rs) launched two repository mock workers in 41.72 ms, served a warm pair in 0.11 ms and retained the second worker when the first stopped. Both were gone after shutdown. The separate [Python model](../scripts/architecture-runtime/renderer.py) uses a worker per slot or a concurrent worker for all slots, 8 KiB per response, four warm rounds and 4 ms per synthetic page. After all requests in a fault round became active, the fixture killed its first worker, checked the exact surviving replies, replaced that worker and verified a fresh round.

| Slots | Cold, per slot / shared | Four warm rounds, per slot / shared | Worker peak sum, KiB | Active requests lost | Recovery, per slot / shared |
| --- | ---: | ---: | ---: | ---: | ---: |
| Two | 50.52 / 49.63 | 24.80 / 24.97 | 50,224 / 25,000 | 1 / 2 | 45.21 / 45.15 |
| Four | 53.89 / 50.00 | 25.34 / 25.29 | 100,376 / 25,184 | 1 / 4 | 45.19 / 44.18 |

Warm paired differences ranged from −0.51 to +1.54 ms at two slots and −0.66 to +0.11 ms at four. Every shared-process fault interrupted all active requests. Every per-slot fault interrupted one. The shared interpreter uses fewer process resources but concentrates failures. These interpreter measurements cannot answer how much memory Chromium uses or whether browser contexts stay isolated. The follow-up below measures native memory and failure handling.

### Native CEF follow-up

The [Linux harness](../bench/cef_slots/slots.c) compares one browser process per slot with a single browser process hosting multiple windows. Each window gets a distinct, non-sharing in-memory request context and a sandboxed offscreen browser. Chromium can use separate child processes in either configuration. Both arms use the same application hooks, helper, SDK, binary and generated data pages. This measures process ownership separately from production navigation, proxy routing, disk caches and snapshot publication.

The [driver](../bench/cef_slots/slots.py) starts a fresh PID and network namespace per arm. It opens each window, checks a cold page and measures four warm rounds. Each page creates a slot-specific 8 KiB DOM text value. Its completion callback runs after a 4 ms timer. The harness checks the actual payload, browser ID, slot, round and receipt order. A control with the right length and wrong content failed. The sixth round blocks every page after its start receipt. While they are all active, sample the process tree, stop the first browser owner with `SIGKILL` and release the survivors. Replace the lost owner and verify a fresh round on every slot. Check that no child survives shutdown.

Reproduce from the checkout root on Linux with GCC, Python, util-linux, unprivileged user namespaces and the matching SDK and renderer from `scripts/install-cef-linux.sh`. The experiment runs without any external network interface. Use disposable test paths for the runtime.

```sh
bash bench/cef_slots/run.sh "$CEF_SDK" "$RENDERER_DIR/pleb-renderer" --repeats 12
```

[Measurements](../bench/cef_slots/linux-x86_64.json) used the `84c7280` renderer headers and helper, CEF 154.0.34 with Chromium 154.0.8037.98, Linux x86-64 6.18.71, GCC 16.2.1 and Python 3.14.10. Each size has 12 pairs with alternating order. All 48 trials finished with 912 verified replies in total. The largest process-tree RSS sample was 3,137,984 KiB, within the 4 GiB trial budget. This is one sample during the hold, so a higher transient peak is possible. RSS sums count shared pages multiple times. Proportional set size (PSS) apportions those pages. Every process supplied PSS for this run.

| Slots | Median metric | Dedicated owners | Shared owner | Shared minus dedicated, paired median [range] |
|---|---|---:|---:|---:|
| 2 | Cold, ms | 133.65 | 138.93 | +4.65 [−1.18, +11.67] |
| 2 | Four warm rounds, ms | 107.48 | 136.15 | +28.30 [+22.60, +36.14] |
| 2 | Replacement and complete round, ms | 128.61 | 139.56 | +11.18 [+1.45, +15.46] |
| 2 | Tree PSS, KiB | 376,956.5 | 292,520.5 | −87,831.5 [−130,535, −48,822] |
| 2 | Surviving pages | 1 | 0 | −1 [−1, −1] |
| 4 | Cold, ms | 162.86 | 158.41 | −4.70 [−8.72, +5.12] |
| 4 | Four warm rounds, ms | 157.42 | 193.85 | +36.86 [+23.21, +48.08] |
| 4 | Replacement and complete round, ms | 135.94 | 158.62 | +23.45 [+16.36, +38.36] |
| 4 | Tree PSS, KiB | 633,139.5 | 346,489.5 | −285,522 [−309,368, −267,614] |
| 4 | Surviving pages | 3 | 0 | −3 [−3, −3] |

Sharing reduced measured memory every time. Cold-start differences changed sign. Dedicated processes were faster for all warm and replacement pairs in this workload and preserved all unrelated pages during the fault. Keep dedicated owners. These fixtures do not establish behavior on remote sites, cross-account persistence, GPU workloads or an independently optimized multiplexer.

## HTTP decompression and CPU admission

The [worker](../src/work.rs) admits at most four CPU jobs per process, shared by direct requests and MCP work. The [HTTP decoder](../src/transport/encoding.rs) releases CPU capacity between network reads. Compressed responses use the original request deadline for both admission and execution. An uncompressed response still appends directly to the result buffer. The HTTP reader groups up to 256 immediately available fragments per decoder call, bounded by the 16 KiB read buffer and remaining encoded body budget. It never waits for another fragment while there are received bytes to decode.

The [paired transfer test](../src/transport/http1.rs) runs the same framing, decoder, input and output limits inline and on the bounded worker. It uses a single-thread Tokio runtime, a new direct loopback HTTP/1.1 connection for each request, and a generated 200 response with `Connection: close`. Timing begins before sending the request and ends when the decoded body is available. Each fixture has two warmup pairs and ten measured pairs, alternating which arm runs first. All 80 measured transfers and 16 warmups matched the original bytes. The encoded sizes below exclude HTTP framing.

This separate run used an Apple M4 Pro with 24 GiB of RAM, macOS 26.7.4, Rust 1.99.1 and the unoptimized test profile without Cronet. Times in this table are **microseconds**. Each level is a median. The change is the median of the ten within-pair differences, with the observed range. The last column takes the longest single poll of each request future, then reports the median of those maxima. That duration measures time spent inside one poll on the async thread. It does not predict a concurrent client's latency.

| Body, decoded / encoded bytes | Inline | Worker | Worker minus inline and range | Longest poll, inline / worker |
| --- | ---: | ---: | ---: | ---: |
| Gzip, 2,048 / 44 | 165 | 176.5 | +15.5 [+3, +34] | 44.5 / 16 |
| Gzip in one-byte chunks, 65,536 / 42,350 | 13,790 | 16,680 | +2,870.5 [+2,608, +3,557] | 13,556.5 / 107.5 |
| Mixed gzip, 2,097,152 / 1,353,125 | 38,993 | 40,038 | +961 [−233, +2,116] | 16,956.5 / 45.5 |
| Gzip wrapped in zlib deflate, 4,194,304 / 391 | 20,561.5 | 20,454.5 | −105.5 [−1,316, +214] | 20,279.5 / 35 |

Fragmented bodies paid the largest scheduling cost. In an exploratory run with a 64-fragment cap, the one-byte fixture had a paired median increase of 9,619 µs and a median longest worker poll of 46.5 µs. Increasing the cap traded more framing work per poll for fewer handoffs. The two cap trials were separate runs. The measurements establish neither an optimal cap nor a release-build throughput estimate.

Cancellation controls use isolated semaphores with the production admission code. Two direct and two MCP callers dropped while their workers were blocked. All four slots and both MCP owners stayed occupied across a 20 ms timer. The fifth admission succeeded 77 µs after a worker was released. A separate test held the sole Tokio blocking thread, dropped a dispatched caller and checked that its queued closure never ran. A decoder test advanced the Tokio clock by six seconds against a five-second deadline. The request timed out, the live worker kept its 1,024-byte daemon charge and the full charge returned 236 µs after release. These release times are single observations. The tests assert resource ownership and eventual release independently of the measured times.

Run the controls and print each ordered pair locally with these commands.

```sh
(
  set -e
  export PLEB_HOME="/tmp/pleb-t-$$-76" PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 CARGO_BUILD_JOBS=2
  mkdir -m 700 "$PLEB_HOME"
  trap 'rmdir "$PLEB_HOME"' EXIT
  ~/.local/bin/cargo test --locked --offline --lib -- work::tests:: \
    transport::encoding::tests::decoder_deadline transport::http1::tests::scheduled_decoding --nocapture
  ~/.local/bin/cargo test --locked --offline --lib -- --ignored --exact \
    transport::http1::tests::paired_compressed_transfers --nocapture
)
```

## Ordered crawl and batch scheduling in production

This follow-up compared the production paths on `b04c853` and the scheduling changes using the unchanged [loopback arms](../scripts/architecture-runtime/schedule.rs). Both binaries used Rust 1.99.1, the unoptimized test profile, the built-in HTTP/1.1 client and the same Apple M4 Pro. Six pairs per case alternated execution order. Each arm ran in a fresh process. The tables give medians in milliseconds. Changes are the median and range of the six paired differences, current minus previous.

The [crawl](../src/crawl.rs) keeps at most four outstanding positions in discovery order. Even a completed response occupies its position until all earlier ones finish. Each position reserves room for a page, with one last position for a possible clip. As a result, small byte budgets can serialize the last few requests. The seed, aliases, failures and skips count against the attempt budget. Child discovery waits for final URLs in the accepted depth so a later redirect cannot turn an earlier link into a duplicate request.

| Crawl with eight links | Previous | Current | Paired change and range |
| --- | ---: | ---: | ---: |
| Requests | 9 | 2 | −7 [−7, −7] |
| Elapsed, ms | 828.77 | 111.75 | −717.19 [−718.44, −703.35] |
| Process peak, KiB | 18,480 | 18,024 | −440 [−544, −368] |

Each run returned two pages totaling 256 bytes with seven remaining frontier items. The inverse test removed the budget and fetched all nine pages. A second graph delayed the first response until the second failed, resolved two aliases to the same page and linked back to that target from another parent. Under a five-attempt limit it reported one unvisited sibling and three queued children. The full traversal visited those children once each.

The [batch scheduler](../src/fetch/batch.rs) gives the earliest unsaturated requested origin a turn. It can inspect two worker widths ahead, up to 32 waiting items. If the visible queue is full or the input ends, an idle worker can start the oldest item. This keeps requests moving through cache lookup and projection while the shared transport enforces two active requests per origin and any learned delay at each hop. Authenticated requests remain serial. Input positions are assigned before scheduling and queued items count towards the JSONL output reserve.

| Jobs / workers | Input | First fast arrival, previous / current | Paired arrival change and range | Total, previous / current | Paired total change and range |
| --- | --- | ---: | ---: | ---: | ---: |
| 12 / 4 | Grouped | 28.28 / 0.92 | −27.16 [−28.30, −26.51] | 39.35 / 39.10 | −0.31 [−1.47, +0.19] |
| 12 / 4 | Alternating | 0.89 / 0.97 | +0.10 [+0.02, +0.16] | 39.12 / 38.23 | −0.47 [−3.29, +1.76] |
| 48 / 16 | Grouped | 70.54 / 3.03 | −68.08 [−68.40, −65.39] | 162.39 / 155.23 | −6.13 [−14.49, +9.63] |
| 48 / 16 | Alternating | 2.35 / 3.16 | +0.57 [−0.01, +1.13] | 159.58 / 159.10 | −1.92 [−8.38, +10.61] |

Grouped inputs reached the second origin sooner in every pair. Alternating input already reached both origins promptly and showed a small median arrival cost. Every range for total completion time crossed zero. An earlier prototype limited whole jobs to two per requested origin. With 48 alternating inputs it added a median 3.83 ms [+0.95, +10.48] to its paired baseline. That motivated filling spare workers at the lookahead boundary. The prototypes ran separately. In the final runs all ordered batch digests matched, each batch retained its one expected failure and both origins peaked at two active requests. Median peak RSS for the grouped 48-job case was 18,440 KiB before and 18,264 KiB after.

The [production controls](../tests/scheduling.rs) hold slow responses until another origin receives a request, then check CLI and MCP output order. They also cover an open input pipe, a closed sink, redirect pacing and serial cookie rotation. To reproduce the measurements, build the same `runtime_study` test at each revision with `--no-run` and invoke each executable with the arguments below, alternating order across six rounds. This example runs a single round on the current revision.

```sh
(
  set -e
  export PLEB_HOME="/tmp/pleb-t-$$-77" PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 CARGO_BUILD_JOBS=2
  mkdir -m 700 "$PLEB_HOME"
  trap 'rmdir "$PLEB_HOME"' EXIT
  ~/.local/bin/cargo test --offline --locked --test scheduling
  for arm in '["production_crawl","tight",4,8]' \
    '["batch","grouped",4,12]' '["batch","alternating",4,12]' \
    '["batch","grouped",16,48]' '["batch","alternating",16,48]'; do
    RUNTIME_STUDY_ARM="$arm" ~/.local/bin/cargo test --offline --locked --test runtime_study -- \
      --ignored --exact runtime_study_arm --nocapture
  done
)
```
