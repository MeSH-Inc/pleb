//! Reserve a complete request's worst-case payload before acquiring any
//! transport slot. No task can hold part of a reservation while awaiting more.
//! Cache residency and protocol header limits are accounted for separately.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::protocol::{
    DaemonRequest, MAX_DIGEST_ENTRY_BYTES, MAX_DIGEST_META_BYTES, MAX_FRAME_BODY_BYTES,
    MAX_SEARCH_REQUEST_BODY_BYTES,
};
use crate::transport::{TransportError, TransportErrorKind};

pub(super) const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const BODY_BUDGET: usize = 2 * MAX_FRAME_BODY_BYTES;

pub(super) struct Admission {
    bytes: u32,
    pub(super) deadline: Instant,
    pub(super) expects_payload: bool,
}

impl Admission {
    pub(super) fn for_request(request: &DaemonRequest) -> Result<Self, TransportError> {
        let invalid = || {
            TransportError::new(
                TransportErrorKind::ProtocolMismatch,
                "invalid daemon body reservation",
            )
        };
        let mut expects_payload = false;
        let (bytes, timeout) = match request {
            DaemonRequest::HttpGet {
                max_body_bytes,
                pdf_max_body_bytes,
                timeout_ms,
                ..
            } => {
                let limit = (*max_body_bytes).max(pdf_max_body_bytes.unwrap_or_default());
                if limit > MAX_FRAME_BODY_BYTES {
                    return Err(invalid());
                }
                (limit, Duration::from_millis(*timeout_ms))
            }
            DaemonRequest::CefRender { timeout_ms, .. } => (
                crate::transport::cef::MAX_HTML_BYTES
                    + crate::transport::reveal::MAX_TOTAL_REVEAL_META_BYTES,
                Duration::from_millis(*timeout_ms),
            ),
            DaemonRequest::SearchHttp {
                max_body_bytes,
                body_bytes,
                timeout_ms,
                ..
            } => {
                if *body_bytes > MAX_SEARCH_REQUEST_BODY_BYTES
                    || *max_body_bytes == 0
                    || *max_body_bytes > MAX_FRAME_BODY_BYTES
                {
                    return Err(invalid());
                }
                expects_payload = *body_bytes != 0;
                let limit = (*max_body_bytes).max(crate::transport::http1::SEARCH_ERROR_BODY_LIMIT);
                (limit + *body_bytes, Duration::from_millis(*timeout_ms))
            }
            DaemonRequest::DigestStore {
                body_bytes,
                meta_bytes,
                ..
            } => {
                if *body_bytes > MAX_DIGEST_ENTRY_BYTES
                    || *meta_bytes == 0
                    || *meta_bytes > MAX_DIGEST_META_BYTES
                {
                    return Err(invalid());
                }
                expects_payload = true;
                (*body_bytes + *meta_bytes, HEADER_READ_TIMEOUT)
            }
            DaemonRequest::DigestLookup { .. } => (
                MAX_DIGEST_ENTRY_BYTES + MAX_DIGEST_META_BYTES,
                HEADER_READ_TIMEOUT,
            ),
            DaemonRequest::Ping | DaemonRequest::Shutdown { .. } => (0, HEADER_READ_TIMEOUT),
        };
        if bytes > BODY_BUDGET {
            return Err(invalid());
        }
        let deadline = Instant::now().checked_add(timeout).ok_or_else(invalid)?;
        Ok(Self {
            bytes: bytes as u32,
            deadline,
            expects_payload,
        })
    }

    pub(super) async fn reserve(
        &self,
        budget: &Arc<Semaphore>,
    ) -> Result<Option<Arc<OwnedSemaphorePermit>>, TransportError> {
        if self.bytes == 0 {
            return Ok(None);
        }
        let permit =
            tokio::time::timeout_at(self.deadline, budget.clone().acquire_many_owned(self.bytes))
                .await
                .map_err(|_| {
                    TransportError::new(
                        TransportErrorKind::Timeout,
                        "daemon body admission timed out",
                    )
                })?
                .map_err(|_| {
                    TransportError::new(
                        TransportErrorKind::Canceled,
                        "daemon body admission stopped",
                    )
                })?;
        Ok(Some(Arc::new(permit)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reservation(bytes: u32) -> Admission {
        Admission {
            bytes,
            deadline: Instant::now() + Duration::from_secs(2),
            expects_payload: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn body_budget_reserves_atomically_and_cancelled_queue_does_not_leak() {
        let budget = Arc::new(Semaphore::new(10));
        let running = reservation(7).reserve(&budget).await.unwrap().unwrap();
        let queued = reservation(6);
        let wait = queued.reserve(&budget);
        tokio::pin!(wait);
        assert!(tokio::time::timeout(Duration::from_millis(1), &mut wait)
            .await
            .is_err());
        // Control traffic bypasses the weighted queue, even behind a large frame.
        let ping = Admission::for_request(&DaemonRequest::Ping).unwrap();
        assert!(ping.reserve(&budget).await.unwrap().is_none());
        assert_eq!(wait.await.unwrap_err().kind, TransportErrorKind::Timeout);
        assert_eq!(budget.available_permits(), 3);

        // Native/CEF workers keep a clone until they release detached buffers.
        let worker = crate::transport::DAEMON_BODY_CAPACITY
            .scope(Some(running), async {
                crate::transport::daemon_body_capacity().unwrap()
            })
            .await;
        assert_eq!(budget.available_permits(), 3);
        drop(worker);
        let full = reservation(10).reserve(&budget).await.unwrap();
        assert_eq!(budget.available_permits(), 0);
        drop(full);
        assert_eq!(budget.available_permits(), 10);
    }

    #[test]
    fn search_reserves_both_directions_and_rejects_overflow_before_allocation() {
        let mut request = DaemonRequest::SearchHttp {
            method: "POST".into(),
            url: "https://example.org".into(),
            headers: vec![],
            body_bytes: 100,
            timeout_ms: 100,
            max_body_bytes: MAX_FRAME_BODY_BYTES,
            expected_protocol_version: None,
            expected_build_id: None,
        };
        assert_eq!(
            Admission::for_request(&request).unwrap().bytes as usize,
            MAX_FRAME_BODY_BYTES + 100
        );
        if let DaemonRequest::SearchHttp { body_bytes, .. } = &mut request {
            *body_bytes = usize::MAX;
        }
        assert!(Admission::for_request(&request).is_err());
    }
}
