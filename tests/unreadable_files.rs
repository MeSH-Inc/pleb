//! Files that pleb cannot read are saved for other tools, and the read still fails.

mod common;

use common::{http_response, MockHttpServer, TempStateDir};
use pleb::fetch::{fetch_document, FetchError, FetchOptions};
use pleb::policy::RenderMode;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01";
const XLSX: &[u8] = b"PK\x03\x04\x14\x00\x06\x00\x08\x00\x00\x00!\x00[Content_Types].xml";
const XLSX_TYPE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

async fn server() -> MockHttpServer {
    MockHttpServer::spawn(|request| match request.route() {
        "/chart.png" => http_response("200 OK", "image/png", &[], PNG),
        "/prices.xlsx" => http_response("200 OK", XLSX_TYPE, &[], XLSX),
        "/broken.pdf" => http_response("200 OK", "application/pdf", &[], b"%PDF-1.7\nbroken\n"),
        "/no-store.png" => {
            http_response("200 OK", "image/png", &[("Cache-Control", "no-store")], PNG)
        }
        "/private.png" => {
            http_response("200 OK", "image/png", &[("Cache-Control", "private")], PNG)
        }
        "/cookie.png" => http_response("200 OK", "image/png", &[("Set-Cookie", "s=1")], PNG),
        _ => http_response("404 Not Found", "text/plain", &[], b""),
    })
    .await
}

fn options(save_unsupported: bool) -> FetchOptions {
    FetchOptions {
        render: RenderMode::Cronet,
        save_unsupported,
        ..Default::default()
    }
}

#[tokio::test]
async fn unsupported_files_are_saved_and_the_read_still_fails() {
    let state = TempStateDir::new();
    let ctx = common::test_context(&state);
    let server = server().await;
    let base = format!("http://localhost:{}", server.addr().port());
    for (path, bytes, extension) in [
        ("/chart.png", PNG, "png"),
        ("/prices.xlsx", XLSX, "xlsx"),
        ("/broken.pdf", b"%PDF-1.7\nbroken\n".as_slice(), "pdf"),
    ] {
        let error = fetch_document(&ctx, &format!("{base}{path}"), &options(true))
            .await
            .unwrap_err();
        assert_eq!(
            (error.exit_code(), error.kind()),
            (5, "unsupported_content_type")
        );
        let file = error
            .saved_file()
            .unwrap_or_else(|| panic!("{path}: {error}"));
        assert_eq!(std::fs::read(&file.path).unwrap(), bytes, "{path}");
        assert_eq!(file.path.extension().unwrap(), extension, "{path}");
        assert!(file.path.starts_with(state.path().join("artifacts")));
        assert!(error.to_string().contains(file.path.to_str().unwrap()));
    }
}

#[tokio::test]
async fn restricted_files_and_reads_that_did_not_ask_are_not_saved() {
    let state = TempStateDir::new();
    let ctx = common::test_context(&state);
    let server = server().await;
    let base = format!("http://localhost:{}", server.addr().port());
    for (path, save) in [
        ("/no-store.png", true),
        ("/private.png", true),
        ("/cookie.png", true),
        ("/chart.png?token=abc", true),
        ("/chart.png?sig=abc", true),
        ("/chart.png", false),
    ] {
        let error = fetch_document(&ctx, &format!("{base}{path}"), &options(save))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                FetchError::UnsupportedContentType {
                    saved_file: None,
                    ..
                }
            ),
            "{path}: {error:?}"
        );
    }
    assert!(!state.path().join("artifacts").exists());
}

#[tokio::test]
async fn the_command_line_names_the_saved_file() {
    let state = TempStateDir::new();
    let server = server().await;
    let url = format!("http://localhost:{}/chart.png", server.addr().port());
    let run = |arguments: Vec<String>| {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_pleb"));
        common::scrub_proxy_env_tokio(&mut command)
            .args(arguments)
            .env("PLEB_HOME", state.path())
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_NO_DAEMON", "1");
        async move { command.output().await.unwrap() }
    };
    let single = run(vec!["--json".into(), "fetch".into(), url.clone()]).await;
    assert_eq!(single.status.code(), Some(5));
    let error: serde_json::Value = serde_json::from_slice(&single.stderr).unwrap();
    let path = error["saved_file"]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), PNG);
    assert_eq!(error["hint"], pleb::fetch::SAVED_FILE_HINT);

    let batch = run(vec!["fetch".into(), "--jsonl".into(), url.clone(), url]).await;
    let row = String::from_utf8(batch.stdout).unwrap();
    let row: serde_json::Value = serde_json::from_str(row.lines().next().unwrap()).unwrap();
    let item = row
        .get("saved_file")
        .unwrap_or(&row["result"]["saved_file"]);
    assert_eq!(item["path"], path, "{row}");
}
