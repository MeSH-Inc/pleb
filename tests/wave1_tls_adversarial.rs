#[path = "common/state_dir.rs"]
mod state_dir;

use pleb::daemon::DaemonResponseHeader;
use pleb::fetch::{fetch_error_advice, fetch_error_hint_for, FetchError, TLS_CERTIFICATE_HINT};
use pleb::surface::Surface;
use pleb::transport::{
    is_retryable_network_error, transport_error_kind, TransportError, TransportErrorKind,
};
use state_dir::TempStateDir;
use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

struct KillChild(Child);

impl Drop for KillChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn w6_tls_certificate_classification_is_message_text_invariant_and_frozen() {
    // 1. Misleading "retryable timeout connection reset" text on TlsCertificate still
    //    fails closed with exit_code=1, kind="transport", never retryable, and emits the
    //    missing-intermediate diagnostic hint.
    let err = anyhow::Error::new(
        TransportError::new(
            TransportErrorKind::TlsCertificate,
            "connection reset timeout immediately_retryable=true",
        )
        .with_retryable(true),
    );
    assert_eq!(
        transport_error_kind(&err),
        Some(TransportErrorKind::TlsCertificate)
    );
    assert!(!is_retryable_network_error(&err));
    let hdr = DaemonResponseHeader::from_error(&err, false);
    let wire = serde_json::to_string(&hdr).unwrap();
    let decoded: DaemonResponseHeader = serde_json::from_str(&wire).unwrap();
    assert_eq!(decoded.error_kind, Some(TransportErrorKind::TlsCertificate));
    assert!(!decoded.error_retryable);
    assert!(wire.contains("\"tls_certificate\""), "{wire}");

    let fetch_err = FetchError::Transport(err);
    assert_eq!(fetch_err.exit_code(), 1);
    assert_eq!(fetch_err.kind(), "transport");
    assert_eq!(
        fetch_error_hint_for(&fetch_err, false, Surface::CliFetch),
        Some(TLS_CERTIFICATE_HINT)
    );
    assert_eq!(
        fetch_error_advice(&fetch_err, false, Surface::McpFetch),
        TLS_CERTIFICATE_HINT
    );

    // 2. Inverse guard: certificate-sounding text on TransportErrorKind::Network must NOT
    //    be sniffed or reclassified into TlsCertificate.
    let net_err = anyhow::Error::new(
        TransportError::new(
            TransportErrorKind::Network,
            "net::ERR_CERT_AUTHORITY_INVALID certificate verify failed",
        )
        .with_retryable(true),
    );
    assert_eq!(
        transport_error_kind(&net_err),
        Some(TransportErrorKind::Network)
    );
    assert!(is_retryable_network_error(&net_err));
    let net_fetch = FetchError::Transport(net_err);
    assert_eq!(net_fetch.exit_code(), 7);
    assert_ne!(
        fetch_error_hint_for(&net_fetch, false, Surface::CliFetch),
        Some(TLS_CERTIFICATE_HINT)
    );
}

#[cfg(unix)]
#[test]
fn w6_cli_fetch_self_signed_loopback_fails_closed_without_retry_or_cef() {
    use std::os::unix::fs::PermissionsExt;

    let state = TempStateDir::new();
    let cert_path = state.path().join("leaf.pem");
    let key_path = state.path().join("leaf.key");
    let count_file = state.path().join("tls-attempts.txt");
    let cef_file = state.path().join("cef-spawns.txt");
    let mock_cef = state.path().join("mock-pleb-renderer");

    let status = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-days",
            "2",
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1",
            "-keyout",
        ])
        .arg(&key_path)
        .arg("-out")
        .arg(&cert_path)
        .stderr(Stdio::null())
        .status()
        .expect("run openssl");
    assert!(status.success(), "openssl failed: {status}");

    let platform = pleb::transport::cef::expected_platform_sandbox();
    let cef_script = format!(
        concat!(
            "#!/usr/bin/env python3\n",
            "# PLEB_RENDERER_PROTOCOL=v6-meta\n",
            "# PLEB_RENDERER_SANDBOX=sandbox-v1\n",
            "# PLEB_RENDERER_POLICY=egress-v2\n",
            "# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\n",
            "import json, sys\n",
            "open({cef_file:?}, 'a').write('spawn\\n')\n",
            "sys.stdout.write(json.dumps({{'ready': True, 'protocol': 'v6-meta', 'sandbox_capability': 'sandbox-v1', 'policy_revision': 'egress-v2', 'lifecycle_capability': 'lifecycle-v2', 'renderer_sandbox': {{'verified': True, 'platform': {platform:?}, 'detail': 'mock'}}, 'error': None, 'error_kind': None}}) + '\\n')\n",
            "sys.stdout.flush()\n",
            "for raw in sys.stdin:\n",
            "    req = json.loads(raw)\n",
            "    open({cef_file:?}, 'a').write('render\\n')\n",
            "    sys.stdout.write(json.dumps({{'status_code': 200, 'final_url': req['url'], 'html_bytes': 0, 'error': None, 'error_kind': None}}) + '\\n')\n",
            "    sys.stdout.flush()\n",
        ),
        cef_file = cef_file.display().to_string(),
        platform = platform,
    );
    fs::write(&mock_cef, cef_script).unwrap();
    fs::set_permissions(&mock_cef, fs::Permissions::from_mode(0o755)).unwrap();

    let server_script = format!(
        concat!(
            "import socket, ssl, threading\n",
            "ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)\n",
            "ctx.load_cert_chain({cert:?}, {key:?})\n",
            "srv = socket.socket()\n",
            "srv.bind(('127.0.0.1', 0))\n",
            "srv.listen(8)\n",
            "print(srv.getsockname()[1], flush=True)\n",
            "def handle(c):\n",
            "    try:\n",
            "        tls = ctx.wrap_socket(c, server_side=True)\n",
            "        tls.close()\n",
            "    except Exception:\n",
            "        c.close()\n",
            "while True:\n",
            "    conn, _ = srv.accept()\n",
            "    with open({count:?}, 'a') as f:\n",
            "        f.write('1\\n')\n",
            "    threading.Thread(target=handle, args=(conn,), daemon=True).start()\n",
        ),
        cert = cert_path.display().to_string(),
        key = key_path.display().to_string(),
        count = count_file.display().to_string(),
    );
    let mut server = KillChild(
        Command::new("python3")
            .args(["-u", "-c", &server_script])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn python TLS server"),
    );
    let mut port_line = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut port_line)
        .unwrap();
    let port: u16 = port_line.trim().parse().expect("valid port");

    let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_DAEMON", "1")
        .env("PLEB_CEF_RENDERER", &mock_cef)
        .args([
            "--json",
            "fetch",
            "--no-cache",
            "--render",
            "auto",
            &format!("https://127.0.0.1:{port}/doc"),
        ])
        .output()
        .expect("run pleb fetch");

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(output.stdout.is_empty(), "expected empty stdout on failure");
    let stderr = String::from_utf8_lossy(&output.stderr);
    // In-process libcronet (PLEB_NO_DAEMON=1) writes its C SSL diagnostic line directly to fd 2
    // before the CLI emits its single JSON error object.
    let json_line = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .expect("JSON error line on stderr");
    let err_json: serde_json::Value =
        serde_json::from_str(json_line).unwrap_or_else(|e| panic!("bad JSON {e}: {stderr}"));
    assert_eq!(err_json["kind"], "transport", "{err_json}");
    assert_eq!(err_json["exit_code"], 1, "{err_json}");
    assert_eq!(err_json["hint"], TLS_CERTIFICATE_HINT, "{err_json}");

    let attempts = fs::read_to_string(&count_file).unwrap_or_default();
    assert_eq!(
        attempts.lines().count(),
        1,
        "expected exactly 1 TLS handshake attempt (zero retry/fallback), got {attempts:?}"
    );
    assert!(
        !cef_file.exists(),
        "CEF renderer must never spawn or run on TLS certificate rejection"
    );
}

#[cfg(unix)]
#[test]
fn a1_cef_tls_certificate_error_fails_closed_without_retry_or_fallback() {
    use std::os::unix::fs::PermissionsExt;

    let state = TempStateDir::new();
    let cef_file = state.path().join("cef-calls.txt");
    let mock_cef = state.path().join("mock-pleb-renderer-tls");
    let platform = pleb::transport::cef::expected_platform_sandbox();
    let cef_script = format!(
        concat!(
            "#!/usr/bin/env python3\n",
            "# PLEB_RENDERER_PROTOCOL=v6-meta\n",
            "# PLEB_RENDERER_SANDBOX=sandbox-v1\n",
            "# PLEB_RENDERER_POLICY=egress-v2\n",
            "# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\n",
            "import json, sys\n",
            "sys.stdout.write(json.dumps({{'ready': True, 'protocol': 'v6-meta', 'sandbox_capability': 'sandbox-v1', 'policy_revision': 'egress-v2', 'lifecycle_capability': 'lifecycle-v2', 'renderer_sandbox': {{'verified': True, 'platform': {platform:?}, 'detail': 'mock'}}, 'error': None, 'error_kind': None}}) + '\\n')\n",
            "sys.stdout.flush()\n",
            "for raw in sys.stdin:\n",
            "    req = json.loads(raw)\n",
            "    open({cef_file:?}, 'a').write('render\\n')\n",
            "    sys.stdout.write(json.dumps({{'status_code': 0, 'final_url': req['url'], 'html_bytes': 0, 'error': 'load error -202', 'error_kind': 'tls_certificate'}}) + '\\n')\n",
            "    sys.stdout.flush()\n",
        ),
        cef_file = cef_file.display().to_string(),
        platform = platform,
    );
    fs::write(&mock_cef, cef_script).unwrap();
    fs::set_permissions(&mock_cef, fs::Permissions::from_mode(0o755)).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
        .env("PLEB_HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .env("PLEB_NO_DAEMON", "1")
        .env("PLEB_CEF_RENDERER", &mock_cef)
        .args([
            "--json",
            "fetch",
            "--no-cache",
            "--render",
            "cef",
            "https://127.0.0.1:1/cert-fail",
        ])
        .output()
        .expect("run pleb fetch --render cef");

    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let json_line = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .expect("JSON error line");
    let err_json: serde_json::Value = serde_json::from_str(json_line).unwrap();
    assert_eq!(err_json["kind"], "transport", "{err_json}");
    assert_eq!(err_json["exit_code"], 1, "{err_json}");
    assert_eq!(err_json["hint"], TLS_CERTIFICATE_HINT, "{err_json}");

    let calls = fs::read_to_string(&cef_file).unwrap_or_default();
    assert_eq!(
        calls.lines().count(),
        1,
        "CEF TLS certificate failure must never retry: {calls:?}"
    );
}

#[cfg(unix)]
#[test]
fn p1_01_cef_tls_certificate_error_stays_terminal_across_network_and_blocked_escalations() {
    use std::os::unix::fs::PermissionsExt;

    let state = TempStateDir::new();
    let cef_file = state.path().join("cef-escalation-calls.txt");
    let mock_cef = state.path().join("mock-pleb-renderer-esc-tls");
    let platform = pleb::transport::cef::expected_platform_sandbox();
    let cef_script = format!(
        concat!(
            "#!/usr/bin/env python3\n",
            "# PLEB_RENDERER_PROTOCOL=v6-meta\n",
            "# PLEB_RENDERER_SANDBOX=sandbox-v1\n",
            "# PLEB_RENDERER_POLICY=egress-v2\n",
            "# PLEB_RENDERER_LIFECYCLE=lifecycle-v2\n",
            "import json, sys\n",
            "sys.stdout.write(json.dumps({{'ready': True, 'protocol': 'v6-meta', 'sandbox_capability': 'sandbox-v1', 'policy_revision': 'egress-v2', 'lifecycle_capability': 'lifecycle-v2', 'renderer_sandbox': {{'verified': True, 'platform': {platform:?}, 'detail': 'mock'}}, 'error': None, 'error_kind': None}}) + '\\n')\n",
            "sys.stdout.flush()\n",
            "for raw in sys.stdin:\n",
            "    req = json.loads(raw)\n",
            "    open({cef_file:?}, 'a').write(req['url'] + '\\n')\n",
            "    sys.stdout.write(json.dumps({{'status_code': 0, 'final_url': req['url'], 'html_bytes': 0, 'error': 'load error -202', 'error_kind': 'tls_certificate'}}) + '\\n')\n",
            "    sys.stdout.flush()\n",
        ),
        cef_file = cef_file.display().to_string(),
        platform = platform,
    );
    fs::write(&mock_cef, cef_script).unwrap();
    fs::set_permissions(&mock_cef, fs::Permissions::from_mode(0o755)).unwrap();

    // Server serves a retryable TCP drop on /net-drop and a browser-eligible 403 on /forbidden.
    let srv_script = concat!(
        "import socket, threading\n",
        "srv = socket.socket()\n",
        "srv.bind(('127.0.0.1', 0))\n",
        "srv.listen(16)\n",
        "print(srv.getsockname()[1], flush=True)\n",
        "def handle(c):\n",
        "    try:\n",
        "        data = c.recv(4096).decode('latin1', 'ignore')\n",
        "        if ' /forbidden ' in data:\n",
        "            body = b'<html><body><p>Access denied</p></body></html>'\n",
        "            hdr = f'HTTP/1.1 403 Forbidden\\r\\nContent-Type: text/html\\r\\nContent-Length: {len(body)}\\r\\nConnection: close\\r\\n\\r\\n'.encode()\n",
        "            c.sendall(hdr + body)\n",
        "        elif ' /robots.txt ' in data:\n",
        "            body = b'User-agent: *\\nAllow: /\\n'\n",
        "            hdr = f'HTTP/1.1 200 OK\\r\\nContent-Type: text/plain\\r\\nContent-Length: {len(body)}\\r\\nConnection: close\\r\\n\\r\\n'.encode()\n",
        "            c.sendall(hdr + body)\n",
        "    finally:\n",
        "        c.close()\n",
        "while True:\n",
        "    conn, _ = srv.accept()\n",
        "    threading.Thread(target=handle, args=(conn,), daemon=True).start()\n",
    );
    let mut server = KillChild(
        Command::new("python3")
            .args(["-u", "-c", srv_script])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn python server"),
    );
    let mut port_line = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut port_line)
        .unwrap();
    let port: u16 = port_line.trim().parse().expect("valid port");

    for path in ["/net-drop", "/forbidden"] {
        let _ = fs::remove_file(&cef_file);
        let url = format!("http://127.0.0.1:{port}{path}");
        let output = Command::new(env!("CARGO_BIN_EXE_pleb"))
            .env("PLEB_HOME", state.path())
            .env("PLEB_NO_HOME_CEF", "1")
            .env("PLEB_NO_KEYCHAIN", "1")
            .env("PLEB_NO_DAEMON", "1")
            .env("PLEB_CEF_RENDERER", &mock_cef)
            .args(["--json", "fetch", "--no-cache", "--render", "auto", &url])
            .output()
            .expect("run pleb fetch");
        assert_eq!(
            output.status.code(),
            Some(1),
            "path={path} stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let json_line = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .expect("JSON error line");
        let err_json: serde_json::Value = serde_json::from_str(json_line).unwrap();
        assert_eq!(err_json["kind"], "transport", "path={path} {err_json}");
        assert_eq!(err_json["exit_code"], 1, "path={path} {err_json}");
        assert_eq!(
            err_json["hint"], TLS_CERTIFICATE_HINT,
            "path={path} {err_json}"
        );
        let calls = fs::read_to_string(&cef_file).unwrap_or_default();
        assert_eq!(
            calls.lines().count(),
            1,
            "path={path} must invoke CEF exactly once without retry: {calls:?}"
        );
    }
}
