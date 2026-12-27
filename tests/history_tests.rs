//! End-to-end and adversarial integration tests for opt-in local acquisition &
//! research receipt history (`pleb history`, `docs/70-opt-in-research-history.md`).

mod common;

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use clap::Parser;
use serde_json::{json, Value};

fn pleb_bin() -> &'static str {
    env!("CARGO_BIN_EXE_pleb")
}

fn spawn_local_server(
    handler: impl Fn(&str, usize) -> (u16, &'static str, String) + Send + Sync + 'static,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    let hits = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(handler);
    let handle = thread::spawn(move || {
        // Handle up to 32 requests then exit cleanly.
        for _ in 0..32 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let h = Arc::clone(&handler);
            let n = hits.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first_line = String::new();
            let _ = reader.read_line(&mut first_line);
            let path = first_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            // Drain headers.
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            if path == "/__shutdown" {
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                break;
            }
            let (status, ct, body) = h(&path, n);
            let _ = write!(
                stream,
                "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        }
    });
    (base, handle)
}

fn shutdown_server(base: &str) {
    if let Some(addr) = base.strip_prefix("http://") {
        if let Ok(mut s) = std::net::TcpStream::connect(addr) {
            let _ = write!(s, "GET /__shutdown HTTP/1.1\r\nHost: localhost\r\n\r\n");
        }
    }
}

fn run_pleb(
    state_dir: &std::path::Path,
    args: &[&str],
    envs: &[(&str, &str)],
) -> std::process::Output {
    let mut cmd = Command::new(pleb_bin());
    cmd.env("PLEB_HOME", state_dir)
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_DAEMON_EXECUTABLE", pleb_bin())
        .env_remove("PLEB_HISTORY")
        .env_remove("PLEB_HISTORY_TAG")
        .args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

#[test]
fn default_off_creates_no_history_dir_on_cli_fetch() {
    let state = common::TempStateDir::new();
    let (base, handle) = spawn_local_server(|_, _| {
        (
            200,
            "text/html; charset=utf-8",
            "<html><head><title>Off Test</title></head><body><main><h1>Hi</h1><p>Body</p></main></body></html>".into(),
        )
    });

    let out = run_pleb(
        state.path(),
        &["fetch", "--no-daemon", &format!("{base}/page")],
        &[],
    );
    shutdown_server(&base);
    let _ = handle.join();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !state.path().join("history").exists(),
        "default off must never create <state_dir>/history/"
    );
}

#[test]
fn authenticated_fetch_never_reads_or_writes_history_even_when_enabled() {
    let state = common::TempStateDir::new();
    let storage_path = state.path().join("session.json");
    std::fs::write(
        &storage_path,
        r#"{"cookies":[{"name":"sid","value":"secret","domain":"localhost","path":"/"}]}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&storage_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Opt into rich mode + include_local.
    let cfg = run_pleb(
        state.path(),
        &[
            "history",
            "config",
            "--mode",
            "rich",
            "--include-local",
            "true",
        ],
        &[],
    );
    assert!(cfg.status.success());

    let (base, handle) = spawn_local_server(|_, _| {
        (
            200,
            "text/html; charset=utf-8",
            "<html><head><title>Secret Account</title></head><body><main><h1>Private</h1><p>Top secret data</p></main></body></html>".into(),
        )
    });
    let localhost_base = base.replace("127.0.0.1", "localhost");

    let out = run_pleb(
        state.path(),
        &[
            "fetch",
            "--no-daemon",
            "--storage-state",
            storage_path.to_str().unwrap(),
            "--cookie-domain",
            "localhost",
            &format!("{localhost_base}/account"),
        ],
        &[],
    );
    shutdown_server(&base);
    let _ = handle.join();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let list = run_pleb(state.path(), &["--json", "history", "list"], &[]);
    assert!(list.status.success());
    let parsed: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(parsed["records"].as_array().unwrap().len(), 0);
}

#[test]
fn opt_in_cli_workflow_local_gate_redaction_timeline_no_history_export_and_session_clear() {
    let state = common::TempStateDir::new();
    let (base, handle) = spawn_local_server(|_path, n| {
        match n {
        0 | 1 => (
            200,
            "text/html; charset=utf-8",
            "<html><head><title>Docs v1</title></head><body><main><h1>Guide</h1><h2>Rate Limits</h2><p>Initial body alpha</p></main></body></html>".into(),
        ),
        2 => (
            200,
            "text/html; charset=utf-8",
            "<html><head><title>Docs v1</title></head><body><!-- rotating nonce 999 --><main><h1>Guide</h1><h2>Rate Limits</h2><p>Initial body alpha</p></main></body></html>".into(),
        ),
        _ => (
            200,
            "text/html; charset=utf-8",
            "<html><head><title>Docs v2</title></head><body><main><h1>Guide</h1><h2>Rate Limits</h2><p>Updated body beta</p></main></body></html>".into(),
        ),
    }
    });

    // 1. Enable rich mode WITHOUT include_local -> loopback fetch must be excluded!
    let c1 = run_pleb(state.path(), &["history", "config", "--mode", "rich"], &[]);
    assert!(c1.status.success());
    let f0 = run_pleb(
        state.path(),
        &[
            "fetch",
            "--no-daemon",
            &format!("{base}/doc?v=1&token=supersecret"),
        ],
        &[],
    );
    assert!(f0.status.success());
    let list0: Value =
        serde_json::from_slice(&run_pleb(state.path(), &["--json", "history", "list"], &[]).stdout)
            .unwrap();
    assert_eq!(list0["records"].as_array().unwrap().len(), 0);

    // 2. Enable include_local -> fetch #1 (v1), #2 (same text, new HTML comment), #3 (updated text), #4 (--no-history).
    let c2 = run_pleb(
        state.path(),
        &["history", "config", "--include-local", "true"],
        &[],
    );
    assert!(c2.status.success());

    let url = format!("{base}/doc?v=1&token=supersecret");
    for _ in 0..3 {
        let r = run_pleb(
            state.path(),
            &["fetch", "--no-daemon", "--no-cache", &url],
            &[("PLEB_HISTORY_TAG", "audit-run")],
        );
        assert!(
            r.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&r.stderr)
        );
    }
    let skipped = run_pleb(
        state.path(),
        &["fetch", "--no-daemon", "--no-cache", "--no-history", &url],
        &[("PLEB_HISTORY_TAG", "audit-run")],
    );
    assert!(skipped.status.success());

    shutdown_server(&base);
    let _ = handle.join();

    // 3. Verify 3 records (4th skipped by --no-history), value-redacted token, preserved ?v=1, pre-slice headings!
    let list = run_pleb(
        state.path(),
        &["--json", "history", "list", "--tag", "audit-run"],
        &[],
    );
    assert!(list.status.success());
    let listed: Value = serde_json::from_slice(&list.stdout).unwrap();
    let records = listed["records"].as_array().unwrap();
    assert_eq!(records.len(), 3);
    let newest = &records[0];
    let stored_url = newest["fetch"]["request_url"].as_str().unwrap();
    assert!(
        stored_url.contains("v=1"),
        "benign param preserved: {stored_url}"
    );
    assert!(
        !stored_url.contains("supersecret"),
        "secret param value must be redacted: {stored_url}"
    );
    assert_eq!(newest["fetch"]["request_query_redacted"], json!(true));
    assert_eq!(newest["fetch"]["final_query_redacted"], json!(true));
    assert_eq!(newest["untrusted_content"], json!(true));
    let headings = newest["fetch"]["headings"].as_array().unwrap();
    assert!(headings.iter().any(|h| h == "Rate Limits"));

    // 4. Verify timeline detects initial -> source_bytes_only -> projected_text_changed!
    let tl_out = run_pleb(state.path(), &["--json", "history", "timeline", &url], &[]);
    assert!(tl_out.status.success());
    let tl: Value = serde_json::from_slice(&tl_out.stdout).unwrap();
    assert_eq!(tl["url_hmac_matched"], json!(true));
    let entries = tl["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["transition"], json!("initial"));
    assert_eq!(entries[1]["transition"], json!("source_bytes_only"));
    assert_eq!(entries[2]["transition"], json!("projected_text_changed"));

    // 5. Verify offline phrase search and show.
    let search_out = run_pleb(
        state.path(),
        &["--json", "history", "search", r#""Rate Limits" Docs"#],
        &[],
    );
    assert!(search_out.status.success());
    let searched: Value = serde_json::from_slice(&search_out.stdout).unwrap();
    assert_eq!(searched["records"].as_array().unwrap().len(), 3);

    let first_id = newest["id"].as_str().unwrap();
    let show_out = run_pleb(state.path(), &["--json", "history", "show", first_id], &[]);
    assert!(show_out.status.success());

    // 6. Verify promote refuses redacted URL cleanly with exit code 6.
    let promote_out = run_pleb(
        state.path(),
        &["--json", "history", "promote", first_id, "audit"],
        &[],
    );
    assert_eq!(promote_out.status.code(), Some(6));
    let promote_err: Value = serde_json::from_slice(&promote_out.stderr).unwrap();
    assert_eq!(promote_err["kind"], json!("invalid_input"));

    // 7. Verify inert Markdown export & stats footprint (no double-counting).
    let export_out = run_pleb(state.path(), &["history", "export", "--format", "md"], &[]);
    assert!(export_out.status.success());
    let md = String::from_utf8_lossy(&export_out.stdout);
    assert!(md.contains("# pleb Acquisition History Export"));
    assert!(md.contains("untrusted"));

    let stats_out = run_pleb(state.path(), &["--json", "stats"], &[]);
    assert!(stats_out.status.success());
    let stats_json: Value = serde_json::from_slice(&stats_out.stdout).unwrap();
    let storage = &stats_json["storage"];
    let history_bytes = storage["history_bytes"].as_u64().unwrap();
    assert!(history_bytes > 0);
    assert!(storage["history_files"].as_u64().unwrap() >= 1);
    let expected_total = storage["page_cache_bytes"].as_u64().unwrap()
        + storage["search_cache_bytes"].as_u64().unwrap_or(0)
        + storage["evidence_bytes"].as_u64().unwrap()
        + storage["artifacts_bytes"].as_u64().unwrap()
        + storage["cef_cache_bytes"].as_u64().unwrap()
        + storage["data_bytes"].as_u64().unwrap()
        + storage["stats_bytes"].as_u64().unwrap()
        + history_bytes
        + storage["other_bytes"].as_u64().unwrap();
    assert_eq!(storage["total_bytes"].as_u64().unwrap(), expected_total);

    // 8. Verify `pleb session clear` preserves history, and `--include-history` wipes segments!
    let clear1 = run_pleb(state.path(), &["--json", "session", "clear"], &[]);
    assert!(clear1.status.success());
    let clear1_json: Value = serde_json::from_slice(&clear1.stdout).unwrap();
    assert_eq!(clear1_json["history_preserved"], json!(true));
    let after_clear1: Value =
        serde_json::from_slice(&run_pleb(state.path(), &["--json", "history", "list"], &[]).stdout)
            .unwrap();
    assert_eq!(after_clear1["records"].as_array().unwrap().len(), 3);

    let clear2 = run_pleb(
        state.path(),
        &["--json", "session", "clear", "--include-history"],
        &[],
    );
    assert!(clear2.status.success());
    let clear2_json: Value = serde_json::from_slice(&clear2.stdout).unwrap();
    assert_eq!(clear2_json["history_cleared"], json!(true));
    let after_clear2: Value =
        serde_json::from_slice(&run_pleb(state.path(), &["--json", "history", "list"], &[]).stdout)
            .unwrap();
    assert_eq!(after_clear2["records"].as_array().unwrap().len(), 0);
    // Config survived `--include-history`.
    let cfg_after: Value = serde_json::from_slice(
        &run_pleb(state.path(), &["--json", "history", "config"], &[]).stdout,
    )
    .unwrap();
    assert_eq!(cfg_after["persisted_mode"], json!("rich"));
}

#[test]
fn mcp_recording_captures_client_name_and_never_stalls_under_lock_contention() {
    let state = common::TempStateDir::new();
    let cfg = run_pleb(
        state.path(),
        &[
            "history",
            "config",
            "--mode",
            "metadata",
            "--include-local",
            "true",
        ],
        &[],
    );
    assert!(cfg.status.success());

    let (base, handle) = spawn_local_server(|_, _| {
        (
            200,
            "text/html; charset=utf-8",
            "<html><head><title>MCP Page</title></head><body><main><h1>Hello MCP</h1></main></body></html>".into(),
        )
    });

    let mut child = Command::new(pleb_bin())
        .env("PLEB_HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_DAEMON_EXECUTABLE", pleb_bin())
        .env_remove("PLEB_HISTORY")
        .args(["mcp", "--no-daemon"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "claude-code-test", "version": "1.0.0" }
        }
    });
    writeln!(stdin, "{init}").unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert!(line.contains("serverInfo"));

    // Call 1: unlocked -> records cleanly with `surface: "mcp"` and `client: "claude-code-test"`.
    let call1 = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "pleb_fetch",
            "arguments": { "url": format!("{base}/mcp1") }
        }
    });
    writeln!(stdin, "{call1}").unwrap();
    line.clear();
    stdout.read_line(&mut line).unwrap();
    let reply1: Value = serde_json::from_str(&line).unwrap();
    assert!(reply1["error"].is_null());

    // Call 2: hold exclusive flock on history.lock -> MCP fetch MUST NOT stall!
    let lock_path = state.path().join("history/history.lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        assert_eq!(
            unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) },
            0
        );
    }

    let start = std::time::Instant::now();
    let call2 = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "pleb_fetch",
            "arguments": { "url": format!("{base}/mcp2") }
        }
    });
    writeln!(stdin, "{call2}").unwrap();
    line.clear();
    stdout.read_line(&mut line).unwrap();
    let elapsed = start.elapsed();
    let reply2: Value = serde_json::from_str(&line).unwrap();
    assert!(reply2["error"].is_null());
    assert!(
        elapsed.as_millis() < 2_000,
        "MCP fetch stalled under history lock contention: {elapsed:?}"
    );
    drop(lock_file);

    drop(stdin);
    let _ = child.wait();
    shutdown_server(&base);
    let _ = handle.join();

    let list: Value =
        serde_json::from_slice(&run_pleb(state.path(), &["--json", "history", "list"], &[]).stdout)
            .unwrap();
    let recs = list["records"].as_array().unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0]["surface"], json!("mcp"));
    assert_eq!(recs[0]["client"], json!("claude-code-test"));
}

#[test]
fn schema_history_is_cli_only_and_hyphen_selector_parses_with_no_history() {
    let state = common::TempStateDir::new();
    let schema_out = run_pleb(state.path(), &["schema", "history"], &[]);
    assert!(schema_out.status.success());
    let doc: Value = serde_json::from_slice(&schema_out.stdout).unwrap();
    assert_eq!(doc["operation"], json!("history"));
    assert_eq!(doc["cli_only"], json!(true));
    assert!(doc.get("tool").is_none());
    assert!(doc.get("mcp_input").is_none());
    let outputs = doc["outputs"].as_object().unwrap();
    for key in [
        "cli_config_json",
        "cli_list_json",
        "cli_search_json",
        "cli_show_json",
        "cli_timeline_json",
        "cli_promote_json",
        "cli_delete_json",
        "cli_prune_json",
        "cli_clear_json",
        "cli_jsonl_item",
    ] {
        assert!(
            outputs.contains_key(key),
            "missing history schema output {key}"
        );
    }

    // Hyphen selector regression with `--no-history`.
    let parsed = pleb::cli::Cli::try_parse_from([
        "pleb",
        "fetch",
        "--focus",
        "-shm",
        "--no-history",
        "https://example.org",
    ])
    .unwrap();
    assert!(parsed.command.no_history());
}

#[test]
fn retention_filters_expired_records_even_when_mode_is_off_and_low_water_cap_evicts() {
    use pleb::history::{
        now_epoch_ms, redact::build_fetch_record, storage::append_record_blocking,
        update_history_config, FetchObservation, HistoryConfig, HistoryConfigUpdate, HistoryMode,
        HistoryQueryFilter,
    };
    use pleb::surface::CallerSurface;

    let state = common::TempStateDir::new();
    update_history_config(
        state.path(),
        HistoryConfigUpdate {
            mode: Some(HistoryMode::Metadata),
            retention_days: Some(7),
            max_total_bytes: Some(1024 * 1024),
            ..Default::default()
        },
    )
    .unwrap();
    let cfg = HistoryConfig {
        mode: HistoryMode::Metadata,
        retention_days: 7,
        max_total_bytes: 1024 * 1024,
        ..HistoryConfig::default()
    };
    let key = [0x11u8; 32];
    let now_ms = now_epoch_ms();
    let old_ts_ms = now_ms.saturating_sub(15 * 86_400_000); // 15 days ago (> 7d retention)

    let old_ctx = pleb::history::redact::RecordBuildContext {
        ts_ms: old_ts_ms,
        surface: CallerSurface::Cli,
        client: None,
        tag: None,
        mode: HistoryMode::Metadata,
        config: &cfg,
        hmac_key: &key,
    };
    let old_rec = build_fetch_record(
        &old_ctx,
        &FetchObservation {
            request_url: "https://example.org/expired".into(),
            ok: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(append_record_blocking(state.path(), &old_rec, 0, &cfg).unwrap());

    let new_ctx = pleb::history::redact::RecordBuildContext {
        ts_ms: now_ms,
        surface: CallerSurface::Cli,
        client: None,
        tag: None,
        mode: HistoryMode::Metadata,
        config: &cfg,
        hmac_key: &key,
    };
    let new_rec = build_fetch_record(
        &new_ctx,
        &FetchObservation {
            request_url: "https://example.org/fresh".into(),
            ok: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(append_record_blocking(state.path(), &new_rec, 0, &cfg).unwrap());

    // Turn recording OFF: expired records must still be filtered out on read!
    update_history_config(
        state.path(),
        HistoryConfigUpdate {
            mode: Some(HistoryMode::Off),
            ..Default::default()
        },
    )
    .unwrap();
    let listed =
        pleb::history::list_history_at(state.path(), &HistoryQueryFilter::default(), now_ms)
            .unwrap();
    assert_eq!(listed.records.len(), 1);
    assert_eq!(listed.records[0].id, new_rec.id);
}

#[test]
fn promote_refuses_truncated_url_receipt() {
    use pleb::history::{
        now_epoch_ms, redact::build_fetch_record, storage::append_record_blocking,
        update_history_config, FetchObservation, HistoryConfig, HistoryConfigUpdate, HistoryMode,
    };
    use pleb::surface::CallerSurface;

    let state = common::TempStateDir::new();
    update_history_config(
        state.path(),
        HistoryConfigUpdate {
            mode: Some(HistoryMode::Metadata),
            ..Default::default()
        },
    )
    .unwrap();
    let cfg = HistoryConfig {
        mode: HistoryMode::Metadata,
        ..HistoryConfig::default()
    };
    let key = [0x22u8; 32];
    let ctx = pleb::history::redact::RecordBuildContext {
        ts_ms: now_epoch_ms(),
        surface: CallerSurface::Cli,
        client: None,
        tag: None,
        mode: HistoryMode::Metadata,
        config: &cfg,
        hmac_key: &key,
    };
    let long_url = format!("https://example.org/{}", "a".repeat(2000));
    let rec = build_fetch_record(
        &ctx,
        &FetchObservation {
            request_url: long_url,
            ok: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(append_record_blocking(state.path(), &rec, 0, &cfg).unwrap());

    let out = run_pleb(
        state.path(),
        &["--json", "history", "promote", &rec.id, "audit"],
        &[],
    );
    assert_eq!(out.status.code(), Some(6));
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["kind"], json!("invalid_input"));
    assert!(
        err["error"].as_str().unwrap_or("").contains("truncated"),
        "expected truncated URL error, got: {err}"
    );
}

#[test]
fn first_history_clear_fences_an_env_only_writer_in_another_process() {
    use pleb::history::{self, FetchObservation, HistoryRecorder, HistoryTicket};
    use pleb::surface::CallerSurface;
    let state = common::TempStateDir::new();
    let start = || {
        let cfg = history::resolve_history_config_with_env(state.path(), Some("metadata"), None);
        HistoryRecorder::from_ticket(
            state.path(),
            CallerSurface::Cli,
            None,
            HistoryTicket {
                enabled: cfg.mode.is_enabled(),
                expected_generation: Some(cfg.health.generation.max(1)),
                mode: cfg.mode,
                active_tag: None,
            },
        )
    };
    let earlier = start();
    assert!(earlier.is_enabled());
    assert!(!history::history_dir(state.path()).exists());

    let clear = run_pleb(state.path(), &["--json", "history", "clear"], &[]);
    assert!(clear.status.success(), "{:?}", clear.stderr);
    let cfg = history::resolve_history_config_with_env(state.path(), None, None);
    assert!(!cfg.mode.is_enabled());
    assert!(cfg.health.generation > 1);
    let obs = FetchObservation {
        request_url: "https://example.org/first".into(),
        ok: true,
        ..Default::default()
    };
    assert!(earlier.record_fetch(&obs).is_none());
    assert!(!history::has_stored_history(state.path()));
    let later = start().record_fetch(&obs).unwrap();
    let listed = history::list_history(state.path(), &Default::default()).unwrap();
    assert_eq!(listed.records.len(), 1);
    assert_eq!(listed.records[0].id, later);
}

#[test]
fn history_jsonl_distinguishes_argument_and_storage_errors_in_one_record() {
    let state = common::TempStateDir::new();
    assert!(run_pleb(state.path(), &["history", "clear"], &[])
        .status
        .success());
    let meta = state.path().join("history/meta.json");
    std::fs::write(&meta, br#"{"schema_version":33,"generation":1}"#).unwrap();
    let check = |args: &[&str], code: i32, kind: &str| {
        let output = run_pleb(state.path(), args, &[]);
        assert_eq!(output.status.code(), Some(code), "{args:?}");
        assert!(output.stdout.is_empty());
        let err = String::from_utf8(output.stderr).unwrap();
        assert_eq!(err.lines().count(), 1, "{err}");
        let body: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(body["exit_code"], code);
        assert_eq!(body["kind"], kind);
    };
    check(
        &["history", "list", "--jsonl", "--since", "nonsense"],
        6,
        "invalid_input",
    );
    check(&["history", "list", "--jsonl"], 1, "runtime_error");
    check(
        &["history", "search", "--jsonl", "test"],
        1,
        "runtime_error",
    );
    check(
        &["history", "export", "--format", "jsonl"],
        1,
        "runtime_error",
    );
}
