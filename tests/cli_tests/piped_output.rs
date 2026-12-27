//! What a reader such as `head` or `grep` sees when it only gets pleb's stdout.
use super::common::TempStateDir;
use std::io::Write as _;
use std::process::{Command, Output, Stdio};

const FETCH: [&str; 6] = [
    "fetch",
    "--render",
    "cronet",
    "--no-daemon",
    "--no-cache",
    "--no-web-bot-auth",
];

fn manual() -> String {
    let steps: String = (0..400)
        .map(|n| format!("Step {n}: close valve {n} of the café line.\n\n"))
        .collect();
    let code: String = (0..200).map(|n| format!("open_valve({n});\n")).collect();
    format!("# Manual\n\n{steps}## Script\n\n```js\n{code}```\n\n## Refund\n\nAsk the desk.\n")
}

/// Runs a shell line in which `pleb` is the test binary.
fn shell(state: &TempStateDir, line: &str) -> Output {
    let exe = env!("CARGO_BIN_EXE_pleb");
    let mut command = Command::new("sh");
    command
        .args(["-c", &format!("pleb() {{ '{exe}' \"$@\"; }}\n{line}")])
        .current_dir(state.path())
        .env("PLEB_HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env_remove("PLEB_CDP_URL");
    super::common::scrub_proxy_env(&mut command);
    command.output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn extract(state: &TempStateDir, args: &[&str]) -> Output {
    crate::pleb(state.path())
        .arg("extract")
        .arg(state.path().join("manual.md"))
        .args(args)
        .output()
        .unwrap()
}

fn with_manual() -> TempStateDir {
    let state = TempStateDir::new();
    std::fs::write(state.path().join("manual.md"), manual()).unwrap();
    state
}

/// `(shown from, shown to, total)` of a leading cut line, and the page after it.
fn split_cut_line(page: &str) -> Option<((usize, usize, usize), &str)> {
    let (line, rest) = page.split_once("\n\n")?;
    let (range, next) = line
        .strip_prefix("[pleb: truncated, showing bytes ")?
        .strip_suffix(']')?
        .split_once("; continue with --offset ")?;
    let (shown, total) = range.split_once(" of ")?;
    let (from, to) = shown.split_once('-')?;
    assert_eq!(to, next, "{line}");
    Some((
        (
            from.parse().unwrap(),
            to.parse().unwrap(),
            total.parse().unwrap(),
        ),
        rest,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_read_says_so_on_a_pipe() {
    let server = super::cli::spawn_cli_test_server().await;
    let base = server.base_url().to_string();
    tokio::task::spawn_blocking(move || {
        let _server = server;
        let state = TempStateDir::new();
        let run = |args: &[&str], path: &str| {
            crate::pleb(state.path())
                .args(FETCH)
                .args(args)
                .arg(format!("{base}{path}"))
                .output()
                .unwrap()
        };
        let missing = run(&[], "/missing");
        assert_eq!(missing.status.code(), Some(3));
        let (line, error) = (text(&missing.stdout), text(&missing.stderr));
        assert!(
            line.starts_with("[pleb: failed with exit code 3: ") && line.ends_with("]\n"),
            "{line}"
        );
        assert_eq!(line.lines().count(), 1, "{line}");
        let message = error.trim_end().strip_prefix("error: ").unwrap();
        assert!(line.contains(message), "{line} / {error}");

        // Validation failures after parsing are failures too.
        let invalid = run(&["--metadata-only"], "/ok");
        assert_eq!(invalid.status.code(), Some(6));
        assert!(text(&invalid.stdout).starts_with("[pleb: failed with exit code 6: "));

        // Output that a program reads as data stays exactly as it was.
        let file = state.path().join("page.md");
        for args in [
            &["-q"][..],
            &["--json"],
            &["--jsonl"],
            &["--raw"],
            &["--stage"],
            &["--format", "html"],
            &["-o", file.to_str().unwrap()],
        ] {
            let output = run(args, "/missing");
            assert_ne!(output.status.code(), Some(0), "{args:?}");
            assert!(!text(&output.stdout).contains("[pleb: "), "{args:?}");
        }
        assert!(!file.exists());

        let fetch = format!("pleb {} {base}", FETCH.join(" "));
        let head = shell(&state, &format!("{fetch}/missing 2>/dev/null | head -5"));
        assert!(text(&head.stdout).starts_with("[pleb: failed with exit code 3: "));
        // `2>&1 |` already carries the error, so it is not repeated.
        let merged = shell(&state, &format!("{fetch}/missing 2>&1 | cat"));
        assert_eq!(text(&merged.stdout), error);
        let saved = shell(&state, &format!("{fetch}/missing > saved.md; cat saved.md"));
        assert_eq!(text(&saved.stdout), "");
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_batch_row_keeps_its_place_on_a_pipe() {
    let server = super::cli::spawn_cli_test_server().await;
    let base = server.base_url().to_string();
    tokio::task::spawn_blocking(move || {
        let _server = server;
        let state = TempStateDir::new();
        let run = |args: &[&str]| {
            crate::pleb(state.path())
                .args(FETCH)
                .args(args)
                .args([
                    format!("{base}/ok"),
                    format!("{base}/missing"),
                    format!("{base}/ok?2"),
                ])
                .output()
                .unwrap()
        };
        let output = run(&[]);
        let page = text(&output.stdout);
        let failed = page
            .find(&format!(
                "[pleb: 2/3 failed with exit code 3: {base}/missing: "
            ))
            .unwrap_or_else(|| panic!("{page}"));
        assert!(page.find("## [1/3]").unwrap() < failed);
        assert!(page.find("## [3/3]").unwrap() > failed);
        assert!(text(&output.stderr).contains(&format!("error [{base}/missing]: ")));
        assert!(!text(&run(&["-q"]).stdout).contains("[pleb: "));
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_rows_stay_inside_the_batch_budget() {
    let server = super::cli::spawn_cli_test_server().await;
    let base = server.base_url().to_string();
    tokio::task::spawn_blocking(move || {
        let _server = server;
        let state = TempStateDir::new();
        let urls: Vec<String> = (0..150)
            .map(|n| format!("{base}/missing/{n}/{}", "long".repeat(80)))
            .collect();
        let run = |args: &[&str]| {
            let output = crate::pleb(state.path())
                .args(FETCH)
                .args(args)
                .args(&urls)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(3));
            text(&output.stdout)
        };
        let page = run(&[]);
        assert!(page.len() <= 32768, "{}", page.len());
        for n in 1..=urls.len() {
            let line = format!("[pleb: {n}/150 failed with exit code 3: fetch separately]\n");
            assert!(page.contains(&line), "{n}: {page:.300}");
        }
        // An explicit cap applies to each page, so the lines keep their URLs.
        assert!(run(&["--max-bytes", "1000"]).contains(&format!("exit code 3: {}: ", urls[149])));
    })
    .await
    .unwrap();
}

#[test]
fn extract_reports_failure_on_a_pipe() {
    let state = TempStateDir::new();
    std::fs::write(
        state.path().join("photo.png"),
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR",
    )
    .unwrap();
    for (path, code) in [("photo.png", 5), ("absent.html", 1)] {
        let output = crate::pleb(state.path())
            .arg("extract")
            .arg(state.path().join(path))
            .output()
            .unwrap();
        let line = text(&output.stdout);
        let exit = output.status.code().unwrap();
        assert!(exit == code || path == "absent.html", "{exit}");
        assert!(
            line.starts_with(&format!("[pleb: failed with exit code {exit}: ")),
            "{line}"
        );
        assert_eq!(line.lines().count(), 1, "{line}");
    }
}

#[test]
fn a_cut_page_starts_with_what_is_missing() {
    let state = with_manual();
    let whole = text(&extract(&state, &["-q"]).stdout);
    for cap in [1000usize, 1600, 4000, 8000, 12_000] {
        let cap_arg = cap.to_string();
        let (mut offset, mut pages) = (0usize, 0);
        loop {
            let output = extract(
                &state,
                &["--max-bytes", &cap_arg, "--offset", &offset.to_string()],
            );
            let page = text(&output.stdout);
            assert!(page.len() <= cap, "{cap}: {}", page.len());
            pages += 1;
            let Some(((from, to, total), body)) = split_cut_line(&page) else {
                assert!(!page.contains("[pleb: ") && page.ends_with("Ask the desk."));
                break;
            };
            assert_eq!((from, total), (offset, whole.len()), "{cap}");
            assert!(to > from && whole.is_char_boundary(to), "{cap}");
            assert!(body.contains("[... truncated]"), "{cap}");
            // Every line before the cut is in the page.
            for line in whole[from..to].lines() {
                assert!(body.contains(line), "{cap} {from}-{to}: {line}");
            }
            assert!(text(&output.stderr).contains(&format!("Next-Offset: {to}\n")));
            offset = to;
        }
        assert!(pages > 1, "{cap}");
    }
    let head = shell(
        &state,
        "pleb extract manual.md --max-bytes 4000 2>/dev/null | head -1",
    );
    assert!(text(&head.stdout).starts_with("[pleb: truncated, showing bytes 0-"));
}

#[test]
fn a_fetched_page_reports_its_default_cut() {
    let state = TempStateDir::new();
    let body = format!("# Manual\n\n{}", "Example café.\n\n".repeat(8000));
    let urls = super::cli::cached_fetch_urls(&state, &body, "text/markdown");
    let run = |args: &[&str]| {
        crate::pleb(state.path())
            .args(["fetch", "--render", "cronet", "--no-daemon"])
            .args(["--source", "literal", "--no-web-bot-auth"])
            .args(args)
            .arg(&urls[0])
            .output()
            .unwrap()
    };
    let output = run(&[]);
    let page = text(&output.stdout);
    let ((from, to, total), _) = split_cut_line(&page).unwrap_or_else(|| panic!("{page:.200}"));
    assert_eq!(from, 0);
    assert!(page.len() <= 32768 && to > 32_000, "{to}");
    assert_eq!(total, run(&["--scope", "full"]).stdout.len());
    assert!(text(&output.stderr).contains(&format!("Next-Offset: {to}\n")));
}

/// Two long cached pages, and `fetch` with the flags that read them offline.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn with_long_pages() -> (TempStateDir, String, String) {
    let state = TempStateDir::new();
    let body = format!("# Manual\n\n{}The end.\n", "Example café.\n\n".repeat(8000));
    let mut urls = super::cli::cached_fetch_urls(&state, &body, "text/markdown");
    let second = urls.remove(1);
    let fetch = "pleb fetch --render cronet --no-daemon --source literal --no-web-bot-auth";
    (state, format!("{fetch} {}", urls[0]), second)
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn a_saved_or_piped_page_is_not_cut_by_default() {
    let (state, fetch, second) = with_long_pages();
    let whole = text(&shell(&state, &format!("{fetch} --scope full")).stdout);
    assert!(whole.len() > 96 * 1024 && whole.ends_with("The end."));
    for line in [
        "PAGE > page.md; cat page.md",
        "PAGE > page.md 2>/dev/null; cat page.md",
        "PAGE 2>/dev/null | cat",
        "PAGE | cat",
        "PAGE | (sleep 0.2; cat)",
        "for n in 1; do PAGE; done | cat",
    ] {
        let page = text(&shell(&state, &line.replace("PAGE", &fetch)).stdout);
        assert_eq!(page.trim_end(), whole, "{line}");
    }
    // stderr shares the destination here, so its lines surround the page.
    for line in ["PAGE 2>&1 | cat", "PAGE > page.md 2>&1; cat page.md"] {
        let page = text(&shell(&state, &line.replace("PAGE", &fetch)).stdout);
        assert!(page.contains(&whole), "{line}: {}", page.len());
        assert!(!page.contains("Next-Offset"), "{line}");
    }
    let batch = text(&shell(&state, &format!("{fetch} {second} | cat")).stdout);
    assert_eq!(batch.matches("The end.").count(), 2, "{}", batch.len());

    // An explicit cap still applies, and says so.
    let capped = text(&shell(&state, &format!("{fetch} --max-bytes 4000 | cat")).stdout);
    assert!(capped.len() <= 4000 && split_cut_line(&capped).is_some());
    // The JSONL budget is a documented contract.
    let rows = text(&shell(&state, &format!("{fetch} {second} --jsonl | cat")).stdout);
    assert!(rows.lines().count() == 2 && rows.len() <= 32768 + 1024);
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn a_page_the_caller_sees_is_still_cut_by_default() {
    let (state, fetch, _) = with_long_pages();
    // The caller holds the pipe itself, as `Command::output` and most agent harnesses do.
    for line in ["PAGE", "PAGE 2>/dev/null", "PAGE 2>&1", "PAGE; true"] {
        let page = text(&shell(&state, &line.replace("PAGE", &fetch)).stdout);
        assert!(page.contains("[... truncated]"), "{line}");
        assert!(page.len() < 34_000 && !page.contains("The end."), "{line}");
    }
    // Claude Code appends stdout and stderr to one file.
    let log = state.path().join("tool.log");
    for line in ["PAGE", "PAGE 2>/dev/null", "PAGE 2> errors.txt"] {
        let _ = std::fs::remove_file(&log);
        let run = format!("({}) >> tool.log 2>&1", line.replace("PAGE", &fetch));
        assert!(shell(&state, &run).status.success(), "{line}");
        let page = std::fs::read_to_string(&log).unwrap();
        assert!(page.contains("[... truncated]"), "{line}");
        assert!(page.len() < 34_000 && !page.contains("The end."), "{line}");
    }
}

#[test]
fn pages_and_selections_that_are_not_cut_short_stay_as_they_were() {
    let state = with_manual();
    let same = |args: &[&str]| {
        let quiet: Vec<&str> = args.iter().copied().chain(["-q"]).collect();
        let (shown, plain) = (extract(&state, args), extract(&state, &quiet));
        assert!(shown.status.success(), "{args:?}");
        if args.contains(&"--json") {
            // Two reads rarely take the same number of milliseconds.
            let [shown, plain] = [shown, plain].map(|output| {
                let mut reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert!(reply["timing_ms"].take().is_u64(), "{args:?}");
                reply
            });
            assert_eq!(shown, plain, "{args:?}");
        } else {
            assert_eq!(text(&shown.stdout), text(&plain.stdout), "{args:?}");
        }
    };
    let whole = extract(&state, &["-q"]).stdout.len();
    same(&[]);
    // An exact fit is not a cut, and a small cap has no room for the line.
    same(&["--max-bytes", &whole.to_string()]);
    same(&["--max-bytes", "300"]);
    // Selections say what they left out in their own way.
    same(&["--focus", "refund", "--max-bytes", "1000"]);
    same(&["--find", "valve 7", "--max-bytes", "1000"]);
    same(&["--outline", "--max-bytes", "1000"]);
    same(&[
        "--section",
        "Script",
        "--section",
        "Refund",
        "--max-bytes",
        "1000",
    ]);
    same(&["--format", "html", "--max-bytes", "1000"]);
    same(&["--json", "--metadata-only", "--max-bytes", "1000"]);

    // A saved file and `2>&1 |` keep the page text alone.
    let quiet = text(&extract(&state, &["-q", "--max-bytes", "4000"]).stdout);
    let saved = shell(
        &state,
        "pleb extract manual.md --max-bytes 4000 > saved.md 2>/dev/null; cat saved.md",
    );
    assert_eq!(text(&saved.stdout), quiet);
    let merged = text(&shell(&state, "pleb extract manual.md --max-bytes 4000 2>&1 | cat").stdout);
    assert!(merged.ends_with(&quiet) && merged.contains("Next-Offset: "));
    assert!(!merged.contains("[pleb: "));
}

#[test]
fn a_focus_miss_does_not_pass_for_a_result() {
    let state = with_manual();
    let args = ["--focus", "warranty", "--max-bytes", "1000"];
    let page = text(&extract(&state, &args).stdout);
    let line = page.lines().next().unwrap();
    let next = line
        .strip_prefix("[pleb: no --focus match, showing bytes 0-")
        .and_then(|rest| rest.split_once(' '))
        .unwrap_or_else(|| panic!("{page}"))
        .0;
    assert!(
        line.ends_with(&format!("; continue without --focus at --offset {next}]")),
        "{line}"
    );
    assert!(page.len() <= 1000 && page.contains("Step 0:"));
}

#[test]
fn one_cut_section_counts_within_the_section() {
    let state = with_manual();
    let args = ["--section", "Script", "--max-bytes", "1000"];
    let page = text(&extract(&state, &args).stdout);
    let ((from, to, total), _) = split_cut_line(&page).unwrap_or_else(|| panic!("{page}"));
    let section = text(&extract(&state, &["--section", "Script", "-q"]).stdout);
    assert_eq!((from, total), (0, section.len()));
    let next = text(
        &extract(
            &state,
            &[
                "--section",
                "Script",
                "--max-bytes",
                "1000",
                "--offset",
                &to.to_string(),
            ],
        )
        .stdout,
    );
    assert_eq!(split_cut_line(&next).unwrap().0 .0, to);
}

#[test]
fn a_reader_that_stops_early_is_not_a_crash() {
    let state = with_manual();
    let mut child = crate::pleb(state.path())
        .args(["extract", "-", "--url", "https://example.org/a.md"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(manual().repeat(8).as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(!text(&output.stderr).contains("panicked"), "{output:?}");
    assert_eq!(output.status.code(), Some(0));
}

/// Commands that print accept a closed pipe, finish, and exit as they otherwise would. `schema`
/// is a machine contract and reports the lost output instead.
#[test]
fn every_printing_command_accepts_a_closed_pipe() {
    use std::io::Read as _;

    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let page = format!("http://{}/a.txt", server.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 6\r\nConnection: close\r\n\r\nplain\n",
            );
        }
    });
    let state = TempStateDir::new();
    let home = TempStateDir::new();
    let raw = [&FETCH[..], &["--raw", &page]].concat();
    let commands: [&[&str]; 9] = [
        &["status"],
        &["status", "--json"],
        &["doctor", "--no-daemon"],
        &["daemon", "status"],
        &["stats"],
        &["auth", "status"],
        &["skill", "print"],
        &["skill", "install"],
        &raw,
    ];
    for args in commands {
        let run = |stdout: Stdio| {
            crate::pleb(state.path())
                .args(args)
                .env("HOME", home.path())
                .env("CODEX_HOME", "")
                .stdout(stdout)
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
                .wait_with_output()
                .unwrap()
        };
        // Drop the reader first, so the very first write already fails.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let closed = run(writer.into());
        let open = run(Stdio::piped());
        assert!(!open.stdout.is_empty(), "{args:?} must print: {open:?}");
        assert_eq!(closed.status.code(), open.status.code(), "{args:?}");
        let errors = text(&closed.stderr);
        assert!(
            !errors.contains("panicked") && !errors.contains("Broken pipe"),
            "{args:?}: {errors}"
        );
        if args == ["skill", "install"] {
            assert!(home.path().join(".agents/skills/pleb/SKILL.md").is_file());
            assert!(text(&open.stdout).contains("Up to date"), "{open:?}");
        }
    }
}
