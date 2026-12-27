#![cfg(unix)]

mod common;

use common::{write_executable, TempStateDir};
use pleb::extract::pdf::{
    measure_pdf_worker_sandbox, probe_pdf_worker_sandbox_status, PdfContainmentReport,
    PdfSandboxPosture, PdfWorkerProbeStatus,
};
use serde_json::{json, Value};

async fn worker_receipt(meta: Value, exit: i32) -> PdfContainmentReport {
    let state = TempStateDir::new();
    let metadata = meta.to_string();
    let mut frame = (metadata.len() as u32).to_be_bytes().to_vec();
    frame.extend(metadata.as_bytes());
    frame.extend(0u32.to_be_bytes());
    state.write_file("response", frame);
    let worker = state.join("worker");
    write_executable(
        &worker,
        &format!(
            "#!/bin/sh\ncd '{}' || exit 1\n/bin/cat > request\n/bin/cat response\nexit {exit}\n",
            state.path().display()
        ),
    );
    let report = measure_pdf_worker_sandbox(Some(&worker)).await;
    let request = std::fs::read(state.join("request")).unwrap();
    let header_len = u32::from_be_bytes(request[..4].try_into().unwrap()) as usize;
    let header: Value = serde_json::from_slice(&request[4..4 + header_len]).unwrap();
    assert_eq!(header["format"], "probe_sandbox");
    assert_eq!(request[4 + header_len..], [0; 4], "no document in probe");
    assert_eq!(
        report.predicted_posture,
        probe_pdf_worker_sandbox_status().posture
    );
    report
}

fn assert_unconfirmed(report: PdfContainmentReport, expected: PdfWorkerProbeStatus) {
    assert_eq!(report.worker_status, expected, "{report:?}");
    let json = serde_json::to_value(report).unwrap();
    for field in ["posture", "kernel_enforced", "rlimits_enforced"] {
        assert_eq!(json.get(field), Some(&Value::Null));
    }
}

#[tokio::test]
async fn limited_worker_receipt_controls_actual_containment() {
    let report = worker_receipt(
        json!({"ok": true, "sandbox_probe": true, "sandbox_posture": "rlimit-only"}),
        0,
    )
    .await;
    assert_eq!(report.worker_status, PdfWorkerProbeStatus::Limited);
    assert_eq!(report.posture, Some(PdfSandboxPosture::RlimitOnly));
    assert_eq!(report.kernel_enforced, Some(false));
    assert_eq!(report.rlimits_enforced, Some(true));
    assert!(report.summary().contains("POSIX limits only"));
}

#[tokio::test]
async fn missing_or_contradictory_evidence_never_inherits_host_prediction() {
    use PdfWorkerProbeStatus::{Failed, Unknown};
    for (meta, exit, expected) in [
        (json!({"ok": true, "sandbox_probe": true}), 0, Unknown),
        (
            json!({"ok": true, "sandbox_posture": "rlimit-only"}),
            0,
            Unknown,
        ),
        (json!({"ok": false, "error": "worker_failed"}), 0, Failed),
        (
            json!({"ok": true, "error": "worker_failed", "sandbox_probe": true, "sandbox_posture": "rlimit-only"}),
            0,
            Failed,
        ),
        (
            json!({"ok": true, "sandbox_probe": true, "sandbox_posture": "rlimit-only"}),
            1,
            Failed,
        ),
    ] {
        assert_unconfirmed(worker_receipt(meta, exit).await, expected);
    }
}

#[tokio::test]
async fn timed_out_probe_is_killed_and_reaped_before_returning() {
    let state = TempStateDir::new();
    let worker = state.join("worker");
    let pid_file = state.join("pid");
    write_executable(
        &worker,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 30\n",
            pid_file.display()
        ),
    );
    assert_unconfirmed(
        measure_pdf_worker_sandbox(Some(&worker)).await,
        PdfWorkerProbeStatus::TimedOut,
    );
    let pid: i32 = std::fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: signal 0 tests only the existence of our own child.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
