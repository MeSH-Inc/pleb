use std::path::Path;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;

use super::{
    predict_pdf_worker_sandbox_posture, supervised_pdf_response, PdfSandboxPosture, PdfWorkerError,
    PdfWorkerFormat, PdfWorkerRequestHeader, PdfWorkerResponse, MAX_PDF_WORKER_RSS_BYTES,
};

const WORKER_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PdfWorkerProbeStatus {
    Confirmed,
    Limited,
    Failed,
    TimedOut,
    Unknown,
}

/// The prediction is independent of the fresh worker's reply. A worker which did not
/// return a usable receipt leaves all three observed containment fields null.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PdfContainmentReport {
    pub predicted_posture: PdfSandboxPosture,
    pub worker_status: PdfWorkerProbeStatus,
    pub posture: Option<PdfSandboxPosture>,
    pub kernel_enforced: Option<bool>,
    /// Required zero hard/soft limits on core, file size, open files and processes.
    /// The separate CPU and address space ceilings remain best-effort.
    pub rlimits_enforced: Option<bool>,
    pub detail: String,
}

impl PdfContainmentReport {
    pub fn summary(&self) -> String {
        format!(
            "Host prediction {}. {}",
            self.predicted_posture.as_str(),
            self.detail
        )
    }

    fn from_worker(
        predicted_posture: PdfSandboxPosture,
        response: Result<PdfWorkerResponse, PdfWorkerError>,
    ) -> Self {
        use PdfWorkerProbeStatus::{Confirmed, Failed, Limited, TimedOut, Unknown};
        let unavailable = |worker_status, detail: &str| Self {
            predicted_posture,
            worker_status,
            posture: None,
            kernel_enforced: None,
            rlimits_enforced: None,
            detail: detail.to_owned(),
        };
        let response = match response {
            Ok(response) => response,
            Err(PdfWorkerError::Timeout) => {
                return unavailable(TimedOut, "PDF worker probe timed out.")
            }
            Err(_) => return unavailable(Failed, "PDF worker probe failed."),
        };
        let posture = match response.meta.sandbox_posture {
            Some(posture) if response.meta.sandbox_probe && compatible(posture) => posture,
            _ => return unavailable(Unknown, "PDF worker returned no usable sandbox receipt."),
        };
        let kernel = posture.is_kernel_enforced();
        let (worker_status, detail) = if kernel {
            (
                Confirmed,
                format!(
                    "PDF worker confirmed {} and POSIX limits.",
                    posture.as_str()
                ),
            )
        } else {
            (
                Limited,
                format!(
                    "PDF worker reported {} with POSIX limits only.",
                    posture.as_str()
                ),
            )
        };
        Self {
            predicted_posture,
            worker_status,
            posture: Some(posture),
            kernel_enforced: Some(kernel),
            rlimits_enforced: Some(true),
            detail,
        }
    }
}

fn compatible(posture: PdfSandboxPosture) -> bool {
    match posture {
        PdfSandboxPosture::Seatbelt => cfg!(target_os = "macos"),
        PdfSandboxPosture::SeccompAllowlist | PdfSandboxPosture::DegradedEnosys => cfg!(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )),
        PdfSandboxPosture::RlimitOnly => true,
    }
}

/// Runs a document-free worker under the normal queue, process, memory, and time
/// bounds. Its receipt is emitted only after the same sandbox setup used for parsing.
pub async fn measure_pdf_worker_sandbox(worker_executable: Option<&Path>) -> PdfContainmentReport {
    let predicted = predict_pdf_worker_sandbox_posture();
    let response = supervised_pdf_response(
        &[],
        PdfWorkerRequestHeader {
            format: PdfWorkerFormat::ProbeSandbox,
            max_pages: 0,
            max_text_bytes: 0,
            strip_concealed_unicode: false,
        },
        worker_executable,
        WORKER_PROBE_TIMEOUT,
        MAX_PDF_WORKER_RSS_BYTES,
    )
    .await;
    PdfContainmentReport::from_worker(predicted, response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::pdf::PdfWorkerResponseMeta;

    #[test]
    fn a_capable_host_cannot_confirm_a_limited_or_silent_worker() {
        let prediction = PdfSandboxPosture::Seatbelt;
        let report = |posture| {
            PdfContainmentReport::from_worker(
                prediction,
                Ok(PdfWorkerResponse {
                    meta: PdfWorkerResponseMeta {
                        ok: true,
                        sandbox_probe: true,
                        sandbox_posture: posture,
                        ..Default::default()
                    },
                    content: String::new(),
                }),
            )
        };
        let limited = report(Some(PdfSandboxPosture::RlimitOnly));
        assert_eq!(limited.worker_status, PdfWorkerProbeStatus::Limited);
        assert_eq!(limited.kernel_enforced, Some(false));
        let silent = report(None);
        assert_eq!(silent.worker_status, PdfWorkerProbeStatus::Unknown);
        assert_eq!(silent.kernel_enforced, None);
        let failed =
            PdfContainmentReport::from_worker(prediction, Err(PdfWorkerError::WorkerFailed));
        assert_eq!(failed.worker_status, PdfWorkerProbeStatus::Failed);
        assert_eq!(failed.kernel_enforced, None);
    }
}
