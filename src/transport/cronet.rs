use anyhow::{bail, Result};
use std::ffi::{CStr, CString};
use std::os::raw::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::oneshot;

use super::cronet_ffi as ffi;
use super::{
    ChallengeTransportError, PublicCaptureDisallowedError, TransportError, TransportErrorKind,
};
use crate::policy::page_cache::{classify_hop_evidence_refusal, PublicCaptureRefusal};

// Linker stub for Cronet_CreateCertVerifierWithPublicKeySHA256, referenced by
// prebuilt macOS arm64 libcronet.a from cronet-go bindings but never called by pleb.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[unsafe(no_mangle)]
pub extern "C" fn Cronet_CreateCertVerifierWithPublicKeySHA256(
    _hashes: *const *const u8,
    _hash_count: usize,
) -> *mut c_void {
    let _ = std::io::Write::write_all(
        &mut std::io::stderr(),
        b"Fatal: Cronet_CreateCertVerifierWithPublicKeySHA256 stub was called; ensure libcronet.a matches the cronet-go bindings.\n",
    );
    std::process::abort();
}

const READ_BUFFER_SIZE: u64 = 32 * 1024;
const ENGINE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Clone, Copy)]
struct RequestHandle(ffi::Cronet_UrlRequestPtr);

unsafe impl Send for RequestHandle {}
unsafe impl Sync for RequestHandle {}

struct DeferredCleanup {
    #[cfg(test)]
    probe: Option<Arc<read_probe::Probe>>,
    request: ffi::Cronet_UrlRequestPtr,
    callback: ffi::Cronet_UrlRequestCallbackPtr,
}

unsafe impl Send for DeferredCleanup {}

struct InFlightGuard(Arc<(Mutex<usize>, Condvar)>);

impl InFlightGuard {
    fn new(in_flight: &Arc<(Mutex<usize>, Condvar)>) -> Self {
        let (lock, _) = &**in_flight;
        let mut count = lock_unpoisoned(lock);
        *count += 1;
        Self(Arc::clone(in_flight))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut count = lock_unpoisoned(lock);
        *count = count.saturating_sub(1);
        if *count == 0 {
            cvar.notify_all();
        }
    }
}

#[derive(Default)]
struct ActiveRequestInner {
    handle: Option<RequestHandle>,
    cancel_thread: Option<std::thread::ThreadId>,
    deferred_destroy: Option<(DeferredCleanup, Option<InFlightGuard>)>,
}

struct CancelGuard {
    active_request: Arc<(Mutex<ActiveRequestInner>, Condvar)>,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        cancel_active_request(&self.active_request);
    }
}

unsafe fn destroy_native_handles(cleanup: DeferredCleanup) {
    // Cronet_UrlRequest_Read transfers buffer ownership to Cronet's IOBufferWithCronet_Buffer,
    // which calls Cronet_Buffer_Destroy when URLRequest tears down.
    if !cleanup.request.is_null() {
        ffi::Cronet_UrlRequest_Destroy(cleanup.request);
    }
    if !cleanup.callback.is_null() {
        ffi::Cronet_UrlRequestCallback_Destroy(cleanup.callback);
    }
    #[cfg(test)]
    if let Some(probe) = &cleanup.probe {
        lock_unpoisoned(&probe.counts).handle_cleanups += 1;
    }
}

fn cancel_active_request(active_request: &Arc<(Mutex<ActiveRequestInner>, Condvar)>) {
    let (lock, cvar) = &**active_request;
    let handle = {
        let mut guard = lock_unpoisoned(lock);
        let Some(handle) = guard.handle.take() else {
            return;
        };
        guard.cancel_thread = Some(std::thread::current().id());
        handle
    };

    unsafe {
        ffi::Cronet_UrlRequest_Cancel(handle.0);
    }

    let deferred = {
        let mut guard = lock_unpoisoned(lock);
        guard.cancel_thread = None;
        let deferred = guard.deferred_destroy.take();
        cvar.notify_all();
        deferred
    };

    if let Some((cleanup, in_flight)) = deferred {
        unsafe {
            destroy_native_handles(cleanup);
        }
        drop(in_flight);
    }
}

struct SendRunnable(ffi::Cronet_RunnablePtr);
unsafe impl Send for SendRunnable {}

struct ExecutorSender {
    tx: Mutex<Option<std::sync::mpsc::Sender<SendRunnable>>>,
}

pub(super) struct CronetRequestOptions<'a> {
    pub(super) politeness: Option<&'a crate::politeness::OriginPoliteness>,
    pub(super) url: &'a str,
    pub(super) headers: &'a [(&'a str, String)],
    pub(super) timeout: Duration,
    pub(super) limits: super::BodySizeLimits,
    pub(super) disable_redirects: bool,
    pub(super) require_public_capture_headers: bool,
    pub(super) named_host: Option<&'a str>,
}

struct StartRequestContext<'a> {
    origin: Option<crate::politeness::OriginPermit>,
    first_refusal: Arc<Mutex<Option<PublicCaptureDisallowedError>>>,
    tx: oneshot::Sender<Result<super::HttpResponse>>,
    active_request: Arc<(Mutex<ActiveRequestInner>, Condvar)>,
    named_host: &'a str,
    deadline: tokio::time::Instant,
}

/// Cronet-backed HTTP engine with Chrome-identical TLS/HTTP2/QUIC.
pub struct Engine {
    storage: std::sync::OnceLock<super::DaemonStorage>,
    #[cfg(test)]
    next_read_probe: Mutex<Option<Arc<read_probe::Probe>>>,
    engine: ffi::Cronet_EnginePtr,
    executor: ffi::Cronet_ExecutorPtr,
    executor_ctx: *mut ExecutorSender,
    executor_thread: Option<std::thread::JoinHandle<()>>,
    in_flight: Arc<(Mutex<usize>, Condvar)>,
}

unsafe impl Send for Engine {}
unsafe impl Sync for Engine {}

impl Engine {
    pub(super) fn retain_daemon_storage(&self, storage: super::DaemonStorage) {
        let _ = self.storage.set(storage);
    }

    pub fn new(storage_path: &Path, user_agent: &str) -> Result<Self> {
        Self::build(Some(storage_path), user_agent, None)
    }

    /// Constructs an ephemeral, disk-free Cronet engine (`HTTP_CACHE_MODE_DISABLED`,
    /// no `storage_path`, no file NetLog) for isolated authenticated sessions.
    pub fn new_ephemeral(user_agent: &str) -> Result<Self> {
        Self::build(None, user_agent, None)
    }

    fn build(
        storage_path: Option<&Path>,
        user_agent: &str,
        experimental_options: Option<&CStr>,
    ) -> Result<Self> {
        let sp = if let Some(path) = storage_path {
            crate::fs_private::ensure_private_dir(path)?;
            Some(CString::new(path.to_string_lossy().as_ref())?)
        } else {
            None
        };

        let ua = CString::new(user_agent)?;

        unsafe {
            let params = ffi::Cronet_EngineParams_Create();
            ffi::Cronet_EngineParams_enable_http2_set(params, true);
            ffi::Cronet_EngineParams_enable_quic_set(params, true);
            ffi::Cronet_EngineParams_enable_brotli_set(params, true);
            ffi::Cronet_EngineParams_user_agent_set(params, ua.as_ptr());
            if let Some(ref sp_c) = sp {
                ffi::Cronet_EngineParams_storage_path_set(params, sp_c.as_ptr());
                // Persist QUIC/HSTS/server-info on disk without Cronet's redundant HTTP body
                // disk cache (pleb owns `page-cache/` with full custody checks; avoids
                // ERR_CACHE_WRITE_FAILURE on concurrent writes).
                ffi::Cronet_EngineParams_http_cache_mode_set(
                    params,
                    ffi::HTTP_CACHE_MODE_DISK_NO_HTTP,
                );
            } else {
                ffi::Cronet_EngineParams_http_cache_mode_set(params, ffi::HTTP_CACHE_MODE_DISABLED);
            }
            ffi::Cronet_EngineParams_enable_check_result_set(params, false);
            if let Some(options) = experimental_options {
                ffi::Cronet_EngineParams_experimental_options_set(params, options.as_ptr());
            }

            let engine = ffi::Cronet_Engine_Create();
            let result = ffi::Cronet_Engine_StartWithParams(engine, params);
            ffi::Cronet_EngineParams_Destroy(params);

            if result != ffi::RESULT_SUCCESS {
                ffi::Cronet_Engine_Destroy(engine);
                bail!("Cronet engine start failed: result={}", result);
            }

            let (tx, rx) = std::sync::mpsc::channel::<SendRunnable>();
            let executor_thread = match std::thread::Builder::new()
                .name("pleb-cronet-exec".to_string())
                .spawn(move || {
                    while let Ok(SendRunnable(cmd)) = rx.recv() {
                        ffi::Cronet_Runnable_Run(cmd);
                        ffi::Cronet_Runnable_Destroy(cmd);
                    }
                }) {
                Ok(handle) => handle,
                Err(err) => {
                    let _ = ffi::Cronet_Engine_Shutdown(engine);
                    ffi::Cronet_Engine_Destroy(engine);
                    bail!("failed to spawn Cronet executor thread: {err}");
                }
            };

            let executor_ctx = Box::into_raw(Box::new(ExecutorSender {
                tx: Mutex::new(Some(tx)),
            }));
            let executor = ffi::Cronet_Executor_CreateWith(executor_execute);
            ffi::Cronet_Executor_SetClientContext(executor, executor_ctx as *mut c_void);

            Ok(Self {
                storage: std::sync::OnceLock::new(),
                #[cfg(test)]
                next_read_probe: Mutex::new(None),
                engine,
                executor,
                executor_ctx,
                executor_thread: Some(executor_thread),
                in_flight: Arc::new((Mutex::new(0), Condvar::new())),
            })
        }
    }

    #[cfg(test)]
    async fn get(
        &self,
        url: &str,
        headers: &[(&str, String)],
        timeout: Duration,
        max_body_bytes: usize,
    ) -> Result<super::HttpResponse> {
        self.get_with_redirects(url, headers, timeout, max_body_bytes, false)
            .await
    }

    #[cfg(test)]
    async fn get_with_redirects(
        &self,
        url: &str,
        headers: &[(&str, String)],
        timeout: Duration,
        max_body_bytes: usize,
        disable_redirects: bool,
    ) -> Result<super::HttpResponse> {
        self.get_with_request_options(CronetRequestOptions {
            politeness: None,
            url,
            headers,
            timeout,
            limits: super::BodySizeLimits {
                base: max_body_bytes,
                pdf: None,
            },
            disable_redirects,
            require_public_capture_headers: false,
            named_host: None,
        })
        .await
    }

    pub(super) async fn get_with_request_options(
        &self,
        req: CronetRequestOptions<'_>,
    ) -> Result<super::HttpResponse> {
        let deadline = tokio::time::Instant::now() + req.timeout;
        let parsed = url::Url::parse(req.url)?;
        let named_host = req
            .named_host
            .or(parsed.host_str())
            .unwrap_or_default()
            .to_string();
        super::destination::check(&parsed, &named_host, req.timeout).await?;
        let timeout_err = || {
            anyhow::Error::new(TransportError::new(
                TransportErrorKind::Timeout,
                format!("Cronet request timed out after {:?}", req.timeout),
            ))
        };
        let request_refusal = if req
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
        {
            Some(PublicCaptureRefusal::TransportUsedCookies)
        } else if req.headers.iter().any(|(name, _)| {
            name.eq_ignore_ascii_case("signature") || name.eq_ignore_ascii_case("authorization")
        }) || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            Some(PublicCaptureRefusal::AuthenticatedRequest)
        } else {
            None
        };
        for attempt in 0..=1 {
            let origin = super::acquire_origin(req.politeness, &parsed, deadline).await?;
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(timeout_err());
            }

            let (tx, rx) = oneshot::channel();
            let active_request =
                Arc::new((Mutex::new(ActiveRequestInner::default()), Condvar::new()));
            let guard = CancelGuard {
                active_request: Arc::clone(&active_request),
            };

            let first_refusal = Arc::new(Mutex::new(
                request_refusal.map(|r| PublicCaptureDisallowedError::new(r, None)),
            ));
            self.start_request(
                &req,
                StartRequestContext {
                    origin,
                    first_refusal: Arc::clone(&first_refusal),
                    tx,
                    active_request,
                    named_host: &named_host,
                    deadline,
                },
            )?;

            let outcome = tokio::time::timeout_at(deadline, rx).await;
            drop(guard);
            let refusal = lock_unpoisoned(&first_refusal).clone();
            let refusal = refusal.filter(|_| req.require_public_capture_headers);
            match (outcome, refusal) {
                (Ok(Ok(Ok(resp))), _) => return Ok(resp),
                (Ok(Ok(Err(error))), _) if error.is::<ChallengeTransportError>() => {
                    return Err(error)
                }
                (_, Some(refusal)) => return Err(refusal.into()),
                (Ok(Ok(Err(err))), None) => {
                    let remaining_after =
                        deadline.saturating_duration_since(tokio::time::Instant::now());
                    let retryable = err.downcast_ref::<TransportError>().is_some_and(|te| {
                        te.kind != TransportErrorKind::TlsCertificate && te.retryable
                    });
                    if attempt == 0 && retryable && remaining_after >= Duration::from_millis(250) {
                        let safe_origin = crate::auth::sanitize_diagnostic_origin(req.url);
                        let kind = super::transport_error_kind(&err);
                        crate::log::debug!(
                            "retrying transient Cronet error once origin={safe_origin} kind={kind:?}"
                        );
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    return Err(err);
                }
                (Ok(Err(_)), None) => {
                    return Err(anyhow::Error::new(TransportError::new(
                        TransportErrorKind::Canceled,
                        "Cronet request canceled",
                    )));
                }
                (Err(_), None) => return Err(timeout_err()),
            }
        }
        unreachable!("attempt loop always returns within two attempts")
    }

    fn start_request(
        &self,
        req: &CronetRequestOptions<'_>,
        ctx: StartRequestContext<'_>,
    ) -> Result<()> {
        let c_url = CString::new(req.url)?;
        let c_method = CString::new("GET").expect("static GET has no NUL");
        let mut c_headers: Vec<(CString, Vec<u8>)> = Vec::with_capacity(req.headers.len());
        for (name, value) in req.headers {
            let mut val_bytes = value.as_bytes().to_vec();
            if val_bytes.contains(&0) {
                crate::auth::zeroize_bytes(&mut val_bytes);
                bail!("header value contains NUL byte");
            }
            val_bytes.push(0);
            c_headers.push((CString::new(*name)?, val_bytes));
        }

        let in_flight_guard = InFlightGuard::new(&self.in_flight);
        let mut chain_evidence = super::HttpCacheEvidence::hop_accumulator(false);
        if let Some(refusal) = lock_unpoisoned(&ctx.first_refusal)
            .as_ref()
            .map(|e| e.refusal)
        {
            if refusal == PublicCaptureRefusal::TransportUsedCookies {
                chain_evidence.transport_used_cookies = true;
            }
            chain_evidence.record_refusal(refusal);
        }
        let state = Box::new(RequestState {
            body: Mutex::new(Vec::new()),
            limits: req.limits,
            effective_max_body_bytes: std::sync::atomic::AtomicUsize::new(req.limits.base),
            disable_redirects: req.disable_redirects,
            require_public_capture_headers: req.require_public_capture_headers,
            first_refusal: ctx.first_refusal,
            #[cfg(test)]
            probe: lock_unpoisoned(&self.next_read_probe).take(),
            chain_evidence: Mutex::new(chain_evidence),
            local_error: Arc::new(Mutex::new(None)),
            named_host: ctx.named_host.to_string(),
            deadline: ctx.deadline,
            runtime: tokio::runtime::Handle::current(),
            intercepted_redirect: Mutex::new(None),
            initial_url: url::Url::parse(req.url).ok(),
            status_code: AtomicI32::new(0),
            final_url: Mutex::new(req.url.to_string()),
            headers: Mutex::new(ParsedCronetHeaders::default()),
            sender: Mutex::new(Some(ctx.tx)),
            request: Mutex::new(std::ptr::null_mut()),
            callback: Mutex::new(std::ptr::null_mut()),
            active_request: ctx.active_request,
            _capacity: super::daemon_body_capacity(),
            _origin: ctx.origin,
            in_flight: Some(in_flight_guard),
        });
        let state_ptr = Box::into_raw(state) as *mut c_void;

        unsafe {
            let callback = ffi::Cronet_UrlRequestCallback_CreateWith(
                on_redirect_received,
                on_response_started,
                on_read_completed,
                on_succeeded,
                on_failed,
                on_canceled,
            );
            ffi::Cronet_UrlRequestCallback_SetClientContext(callback, state_ptr);

            let params = ffi::Cronet_UrlRequestParams_Create();
            ffi::Cronet_UrlRequestParams_http_method_set(params, c_method.as_ptr());

            for (cn, cv) in &mut c_headers {
                let h = ffi::Cronet_HttpHeader_Create();
                ffi::Cronet_HttpHeader_name_set(h, cn.as_ptr());
                ffi::Cronet_HttpHeader_value_set(h, cv.as_ptr() as ffi::Cronet_String);
                ffi::Cronet_UrlRequestParams_request_headers_add(params, h);
                ffi::Cronet_HttpHeader_Destroy(h);
                crate::auth::zeroize_bytes(cv);
            }

            let request = ffi::Cronet_UrlRequest_Create();
            let result = ffi::Cronet_UrlRequest_InitWithParams(
                request,
                self.engine,
                c_url.as_ptr(),
                params,
                callback,
                self.executor,
            );
            ffi::Cronet_UrlRequestParams_Destroy(params);

            if result != ffi::RESULT_SUCCESS {
                abort_unstarted_request(state_ptr, request, callback);
                bail!("Cronet request init failed: result={}", result);
            }

            let state_ref = &*(state_ptr as *const RequestState);
            *lock_unpoisoned(&state_ref.request) = request;
            *lock_unpoisoned(&state_ref.callback) = callback;
            lock_unpoisoned(&state_ref.active_request.0).handle = Some(RequestHandle(request));

            let start_result = ffi::Cronet_UrlRequest_Start(request);
            if start_result != ffi::RESULT_SUCCESS {
                lock_unpoisoned(&state_ref.active_request.0).handle = None;
                abort_unstarted_request(state_ptr, request, callback);
                bail!("Cronet request start failed: result={}", start_result);
            }

            Ok(())
        }
    }
}

struct DeferredEngineTeardown {
    engine: ffi::Cronet_EnginePtr,
    executor: ffi::Cronet_ExecutorPtr,
    executor_ctx: *mut ExecutorSender,
    executor_thread: Option<std::thread::JoinHandle<()>>,
    in_flight: Arc<(Mutex<usize>, Condvar)>,
}

unsafe impl Send for DeferredEngineTeardown {}

unsafe fn finalize_native_engine_teardown(
    engine: ffi::Cronet_EnginePtr,
    executor: ffi::Cronet_ExecutorPtr,
    executor_ctx: *mut ExecutorSender,
    executor_thread: Option<std::thread::JoinHandle<()>>,
) -> bool {
    let shutdown_rc = ffi::Cronet_Engine_Shutdown(engine);
    if shutdown_rc != ffi::RESULT_SUCCESS {
        crate::log::warn!(
            "Cronet_Engine_Shutdown returned {}; keeping native handles alive to avoid UAF",
            shutdown_rc
        );
        return false;
    }
    ffi::Cronet_Engine_Destroy(engine);

    if !executor_ctx.is_null() {
        let sender = &*executor_ctx;
        let _ = lock_unpoisoned(&sender.tx).take();
    }
    if let Some(handle) = executor_thread {
        let _ = handle.join();
    }
    ffi::Cronet_Executor_Destroy(executor);
    if !executor_ctx.is_null() {
        drop(Box::from_raw(executor_ctx));
    }
    true
}

impl Drop for Engine {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.in_flight;
        let guard = lock_unpoisoned(lock);
        if let Some(storage) = self.storage.take() {
            // The daemon retires its persistent client on a blocking worker.
            // The worker owns the lock through the last callback and executor
            // join, even if the Tokio supervisor itself was cancelled.
            let guard = cvar
                .wait_while(guard, |n| *n > 0)
                .unwrap_or_else(|e| e.into_inner());
            drop(guard);
            let finished = unsafe {
                finalize_native_engine_teardown(
                    self.engine,
                    self.executor,
                    self.executor_ctx,
                    self.executor_thread.take(),
                )
            };
            if !finished {
                // Native state remains live. Keep the OS lock until process exit.
                std::mem::forget(storage.into_lock());
            }
            return;
        }
        let (guard, timeout_res) =
            match cvar.wait_timeout_while(guard, ENGINE_DRAIN_TIMEOUT, |count| *count > 0) {
                Ok(res) => res,
                Err(poisoned) => poisoned.into_inner(),
            };
        let remaining = *guard;
        drop(guard);

        if timeout_res.timed_out() && remaining > 0 {
            // Transfer ownership to an off-network cleanup thread that waits
            // for terminal completion, shuts down Cronet, and joins the worker.
            let deferred = DeferredEngineTeardown {
                engine: self.engine,
                executor: self.executor,
                executor_ctx: self.executor_ctx,
                executor_thread: self.executor_thread.take(),
                in_flight: Arc::clone(&self.in_flight),
            };
            self.executor_ctx = std::ptr::null_mut();
            let _ = std::thread::Builder::new()
                .name("pleb-cronet-drain".to_string())
                .spawn(move || {
                    let deferred = deferred;
                    let (lock, cvar) = &*deferred.in_flight;
                    let mut guard = lock_unpoisoned(lock);
                    while *guard > 0 {
                        guard = match cvar.wait(guard) {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                    }
                    drop(guard);
                    unsafe {
                        let _ = finalize_native_engine_teardown(
                            deferred.engine,
                            deferred.executor,
                            deferred.executor_ctx,
                            deferred.executor_thread,
                        );
                    }
                });
            return;
        }

        let thread = self.executor_thread.take();
        let ctx = self.executor_ctx;
        self.executor_ctx = std::ptr::null_mut();
        unsafe {
            let _ = finalize_native_engine_teardown(self.engine, self.executor, ctx, thread);
        }
    }
}

unsafe fn abort_unstarted_request(
    state_ptr: *mut c_void,
    request: ffi::Cronet_UrlRequestPtr,
    callback: ffi::Cronet_UrlRequestCallbackPtr,
) {
    let boxed = Box::from_raw(state_ptr as *mut RequestState);
    destroy_native_handles(DeferredCleanup {
        #[cfg(test)]
        probe: boxed.probe.clone(),
        request,
        callback,
    });
    drop(boxed);
}

fn cancel_state_request(state: &RequestState) {
    let active = Arc::clone(&state.active_request);
    cancel_active_request(&active);
}

unsafe fn cstr_to_string(ptr: ffi::Cronet_String) -> Option<String> {
    (!ptr.is_null()).then(|| CStr::from_ptr(ptr).to_string_lossy().into_owned())
}

unsafe fn response_info_url(info: ffi::Cronet_UrlResponseInfoPtr) -> Option<String> {
    (!info.is_null())
        .then(|| cstr_to_string(ffi::Cronet_UrlResponseInfo_url_get(info)))
        .flatten()
        .filter(|s| !s.is_empty())
}

struct InterceptedRedirect {
    status_code: u16,
    final_url: String,
    headers: ParsedCronetHeaders,
}

struct RequestState {
    body: Mutex<Vec<u8>>,
    limits: super::BodySizeLimits,
    effective_max_body_bytes: std::sync::atomic::AtomicUsize,
    disable_redirects: bool,
    require_public_capture_headers: bool,
    first_refusal: Arc<Mutex<Option<PublicCaptureDisallowedError>>>,
    #[cfg(test)]
    probe: Option<Arc<read_probe::Probe>>,
    chain_evidence: Mutex<super::HttpCacheEvidence>,
    local_error: Arc<Mutex<Option<anyhow::Error>>>,
    named_host: String,
    deadline: tokio::time::Instant,
    runtime: tokio::runtime::Handle,
    intercepted_redirect: Mutex<Option<InterceptedRedirect>>,
    initial_url: Option<url::Url>,
    status_code: AtomicI32,
    final_url: Mutex<String>,
    headers: Mutex<ParsedCronetHeaders>,
    sender: Mutex<Option<oneshot::Sender<Result<super::HttpResponse>>>>,
    request: Mutex<ffi::Cronet_UrlRequestPtr>,
    callback: Mutex<ffi::Cronet_UrlRequestCallbackPtr>,
    active_request: Arc<(Mutex<ActiveRequestInner>, Condvar)>,
    // Struct fields drop in declaration order. Discard any partial body
    // before returning its byte budget and origin slot, then signal drain.
    _capacity: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    _origin: Option<crate::politeness::OriginPermit>,
    in_flight: Option<InFlightGuard>,
}

#[derive(Default)]
struct ParsedCronetHeaders {
    content_type: Option<String>,
    link_header: Option<String>,
    location_header: Option<String>,
    set_cookies: Vec<String>,
    diagnostics: super::DiagnosticHeaders,
    cache_evidence: super::HttpCacheEvidence,
}

impl ParsedCronetHeaders {
    fn into_response(self, status: u16, final_url: String, body: Vec<u8>) -> super::HttpResponse {
        super::HttpResponse {
            status,
            final_url,
            content_type: self.content_type,
            link_header: self.link_header,
            location_header: self.location_header,
            set_cookies: self.set_cookies,
            diagnostics: self.diagnostics,
            cache_evidence: self.cache_evidence,
            body,
        }
    }
}

unsafe fn parse_cronet_response_headers(
    info: ffi::Cronet_UrlResponseInfoPtr,
    capture_location: bool,
) -> ParsedCronetHeaders {
    let mut parsed = ParsedCronetHeaders::default();
    if info.is_null() {
        return parsed;
    }
    parsed.cache_evidence.cache_evidence_complete = true;

    let mut link_values: Vec<String> = Vec::new();
    let header_count = ffi::Cronet_UrlResponseInfo_all_headers_list_size(info);
    for i in 0..header_count {
        let header = ffi::Cronet_UrlResponseInfo_all_headers_list_at(info, i);
        if header.is_null() {
            continue;
        }
        let name_ptr = ffi::Cronet_HttpHeader_name_get(header);
        let value_ptr = ffi::Cronet_HttpHeader_value_get(header);
        if !name_ptr.is_null() && !value_ptr.is_null() {
            let name_c = CStr::from_ptr(name_ptr);
            let value_c = CStr::from_ptr(value_ptr);
            let (name_cow, value_cow) = match (name_c.to_str(), value_c.to_str()) {
                (Ok(name), Ok(value)) => {
                    parsed.diagnostics.capture_header(name, value);
                    parsed.cache_evidence.capture_header(name, value);
                    (
                        std::borrow::Cow::Borrowed(name),
                        std::borrow::Cow::Borrowed(value),
                    )
                }
                (Ok(name), Err(_)) => {
                    if crate::transport::is_cache_policy_header_name(name)
                        || name.eq_ignore_ascii_case("set-cookie")
                    {
                        parsed.cache_evidence.cache_evidence_complete = false;
                    }
                    let value = value_c.to_string_lossy();
                    parsed.diagnostics.capture_header(name, &value);
                    if name.eq_ignore_ascii_case("set-cookie") {
                        parsed.cache_evidence.had_set_cookie_any_hop = true;
                    }
                    (std::borrow::Cow::Borrowed(name), value)
                }
                (Err(_), _) => {
                    parsed.cache_evidence.cache_evidence_complete = false;
                    (name_c.to_string_lossy(), value_c.to_string_lossy())
                }
            };
            let name = name_cow.as_ref();
            if name.eq_ignore_ascii_case("content-type") && parsed.content_type.is_none() {
                parsed.content_type = Some(value_cow.into_owned());
            } else if name.eq_ignore_ascii_case("link") {
                if !value_cow.is_empty() {
                    link_values.push(value_cow.into_owned());
                }
            } else if name.eq_ignore_ascii_case("set-cookie") {
                if !value_cow.is_empty() {
                    parsed.set_cookies.push(value_cow.into_owned());
                }
            } else if capture_location
                && name.eq_ignore_ascii_case("location")
                && parsed.location_header.is_none()
                && !value_cow.is_empty()
            {
                parsed.location_header = Some(value_cow.into_owned());
            }
        }
    }

    parsed.link_header = (!link_values.is_empty()).then(|| link_values.join(", "));
    parsed
}

unsafe fn with_state<R>(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    f: impl FnOnce(&RequestState) -> R,
) -> R {
    let ctx = ffi::Cronet_UrlRequestCallback_GetClientContext(callback);
    let state = &*(ctx as *const RequestState);
    f(state)
}

fn complete(state: &RequestState, result: Result<super::HttpResponse>) {
    if let Some(tx) = lock_unpoisoned(&state.sender).take() {
        // Cancel races the network thread. Even a queued success or retryable
        // native error cannot supersede a failed read or redirect check.
        let result = match lock_unpoisoned(&state.local_error).take() {
            Some(error) => Err(error),
            None => result,
        };
        let _ = tx.send(result);
    }
}

unsafe extern "C" fn executor_execute(
    executor: ffi::Cronet_ExecutorPtr,
    command: ffi::Cronet_RunnablePtr,
) {
    let ctx = ffi::Cronet_Executor_GetClientContext(executor) as *const ExecutorSender;
    if !ctx.is_null() {
        let sender = &*ctx;
        let guard = lock_unpoisoned(&sender.tx);
        if let Some(ref tx) = *guard {
            if tx.send(SendRunnable(command)).is_ok() {
                return;
            }
        }
    }
    // Executor already torn down; destroy unexecuted runnable cleanly.
    ffi::Cronet_Runnable_Destroy(command);
}

fn record_hop_refusal(
    state: &RequestState,
    evidence: &mut super::HttpCacheEvidence,
    mime: Option<&str>,
) -> bool {
    evidence.anonymous_cache_request = !state.require_public_capture_headers;
    let mut first_refusal = lock_unpoisoned(&state.first_refusal);
    if first_refusal.is_none() {
        // The request header and URL checks seed first_refusal before dispatch.
        *first_refusal = classify_hop_evidence_refusal(evidence)
            .map(|r| PublicCaptureDisallowedError::new(r, mime));
    }
    state.require_public_capture_headers && first_refusal.is_some()
}

// Following only posts work to the network thread. Serialize it with
// cancellation for both same-host and asynchronously checked redirects.
fn follow_if_active(active: &Mutex<ActiveRequestInner>) -> Result<()> {
    let inner = lock_unpoisoned(active);
    if let Some(handle) = inner.handle {
        let rc = unsafe { ffi::Cronet_UrlRequest_FollowRedirect(handle.0) };
        if rc != ffi::RESULT_SUCCESS {
            return Err(TransportError::new(
                TransportErrorKind::Network,
                format!("Cronet FollowRedirect failed: result={rc}"),
            )
            .into());
        }
    }
    Ok(())
}

/// Looks up the redirect's host off the executor thread, which every request shares, and then
/// follows the redirect or cancels the request.
fn follow_after_check(state: &RequestState, target: url::Url) {
    let active_request = Arc::clone(&state.active_request);
    let local_error = Arc::clone(&state.local_error);
    let named_host = state.named_host.clone();
    let deadline = state.deadline;
    // The request may end during the lookup, so the task must not hold on to `state`.
    state.runtime.spawn(async move {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let result = super::destination::check(&target, &named_host, remaining)
            .await
            .and_then(|_| follow_if_active(&active_request.0));
        if let Err(error) = result {
            *lock_unpoisoned(&local_error) = Some(error);
            cancel_active_request(&active_request);
        }
    });
}

unsafe extern "C" fn on_redirect_received(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    _request: ffi::Cronet_UrlRequestPtr,
    info: ffi::Cronet_UrlResponseInfoPtr,
    new_location: ffi::Cronet_String,
) {
    with_state(callback, |state| {
        if lock_unpoisoned(&state.active_request.0).handle.is_none() {
            return;
        }
        let mut hop_headers = parse_cronet_response_headers(info, state.disable_redirects);
        if record_hop_refusal(
            state,
            &mut hop_headers.cache_evidence,
            hop_headers.content_type.as_deref(),
        ) {
            cancel_state_request(state);
            return;
        }
        {
            let mut chain = lock_unpoisoned(&state.chain_evidence);
            hop_headers.cache_evidence.merge_hop(&chain);
            *chain = hop_headers.cache_evidence.clone();
        }
        let raw_loc = cstr_to_string(new_location).unwrap_or_default();

        if state.disable_redirects {
            let status_code = (!info.is_null())
                .then(|| ffi::Cronet_UrlResponseInfo_http_status_code_get(info))
                .filter(|code| (300..400).contains(code))
                .map_or(302, |code| code as u16);
            let final_url = response_info_url(info)
                .unwrap_or_else(|| lock_unpoisoned(&state.final_url).clone());
            let mut headers = hop_headers;
            headers.location_header = (!raw_loc.is_empty())
                .then_some(raw_loc)
                .or(headers.location_header);
            *lock_unpoisoned(&state.intercepted_redirect) = Some(InterceptedRedirect {
                status_code,
                final_url,
                headers,
            });
            cancel_state_request(state);
            return;
        }

        let resolved = url::Url::parse(&raw_loc).ok().or_else(|| {
            let current = lock_unpoisoned(&state.final_url).clone();
            url::Url::parse(&current)
                .ok()
                .and_then(|u| u.join(&raw_loc).ok())
        });
        let allowed = match (&state.initial_url, &resolved) {
            (Some(origin), Some(target)) => crate::policy::is_safe_redirect_url(origin, target),
            _ => false,
        };
        if !allowed {
            let target_desc = resolved
                .as_ref()
                .map(|u| u.as_str().to_string())
                .unwrap_or(raw_loc);
            *lock_unpoisoned(&state.local_error) = Some(anyhow::Error::new(TransportError::new(
                TransportErrorKind::RedirectBlocked,
                format!("blocked unsafe redirect to {target_desc}"),
            )));
            cancel_state_request(state);
            return;
        }
        if let Some(target) = resolved {
            lock_unpoisoned(&state.chain_evidence)
                .redirect_urls
                .push(target.to_string());
            *lock_unpoisoned(&state.final_url) = target.to_string();
            if !super::destination::is_named(&target, &state.named_host) {
                follow_after_check(state, target);
                return;
            }
        }
        if let Err(error) = follow_if_active(&state.active_request.0) {
            *lock_unpoisoned(&state.local_error) = Some(error);
            cancel_state_request(state);
        }
    });
}

unsafe extern "C" fn on_response_started(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    _request: ffi::Cronet_UrlRequestPtr,
    info: ffi::Cronet_UrlResponseInfoPtr,
) {
    with_state(callback, |state| {
        if lock_unpoisoned(&state.active_request.0).handle.is_none() {
            return;
        }
        let code = ffi::Cronet_UrlResponseInfo_http_status_code_get(info);
        state.status_code.store(code, Ordering::SeqCst);

        if let Some(final_url) = response_info_url(info) {
            *lock_unpoisoned(&state.final_url) = final_url;
        }
        let final_url_now = lock_unpoisoned(&state.final_url).clone();
        let mut parsed_headers = parse_cronet_response_headers(info, (300..400).contains(&code));
        let status = code as u16;
        if let Some(challenge) = crate::classify::classify_definitive_challenge_headers(
            status,
            &parsed_headers.diagnostics,
        ) {
            complete(
                state,
                Err(ChallengeTransportError {
                    url: final_url_now,
                    status,
                    block_reason: challenge.block_reason(),
                    reason: challenge.to_string(),
                }
                .into()),
            );
            cancel_state_request(state);
            return;
        }
        if record_hop_refusal(
            state,
            &mut parsed_headers.cache_evidence,
            parsed_headers.content_type.as_deref(),
        ) && !super::status_defers_public_capture_refusal(status)
        {
            cancel_state_request(state);
            return;
        }
        let eff_limit = super::effective_response_body_limit(
            state.limits,
            parsed_headers.content_type.as_deref(),
            &final_url_now,
        );
        state
            .effective_max_body_bytes
            .store(eff_limit, Ordering::SeqCst);
        *lock_unpoisoned(&state.headers) = parsed_headers;

        let buffer = ffi::Cronet_Buffer_Create();
        #[cfg(test)]
        if let Some(probe) = &state.probe {
            probe.init_buffer(buffer);
        } else {
            ffi::Cronet_Buffer_InitWithAlloc(buffer, READ_BUFFER_SIZE);
        }
        #[cfg(not(test))]
        ffi::Cronet_Buffer_InitWithAlloc(buffer, READ_BUFFER_SIZE);
        advance_read(state, buffer, 0);
    });
}

fn read_error_retains_buffer_ownership(rc: std::os::raw::c_int) -> bool {
    matches!(
        rc,
        ffi::RESULT_ILLEGAL_ARGUMENT
            | ffi::RESULT_ILLEGAL_STATE
            | ffi::RESULT_ILLEGAL_STATE_UNEXPECTED_READ
    ) || ((-299..=-100).contains(&rc))
}

unsafe extern "C" fn on_read_completed(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    _request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
    buffer: ffi::Cronet_BufferPtr,
    bytes_read: u64,
) {
    with_state(callback, |state| {
        #[cfg(test)]
        if let Some(probe) = &state.probe {
            probe.on_callback();
        }
        advance_read(state, buffer, bytes_read);
    });
}

// Each nonterminal read callback hands the buffer back to us. Once submitted,
// only a pre-wrap validation failure leaves it in the caller's custody.
struct ReadBuffer<'a> {
    state: &'a RequestState,
    raw: ffi::Cronet_BufferPtr,
}

impl Drop for ReadBuffer<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            #[cfg(test)]
            if let Some(probe) = &self.state.probe {
                lock_unpoisoned(&probe.counts).caller_releases += 1;
            }
            unsafe { ffi::Cronet_Buffer_Destroy(self.raw) }
        }
    }
}

fn read_failure() -> anyhow::Error {
    TransportError::new(TransportErrorKind::Network, "cronet read call failed").into()
}

impl ReadBuffer<'_> {
    unsafe fn submit(mut self, bytes_read: u64) -> Result<()> {
        // Read only posts work to the network thread. Serialize the append
        // and resubmission with CancelGuard taking the live handle. A queued
        // callback after cancellation only relinquishes its returned buffer.
        let active = lock_unpoisoned(&self.state.active_request.0);
        let Some(RequestHandle(request)) = active.handle else {
            return Ok(());
        };
        if bytes_read > 0 {
            let data = ffi::Cronet_Buffer_GetData(self.raw).cast::<u8>();
            if data.is_null() || bytes_read > READ_BUFFER_SIZE {
                return Err(read_failure());
            }
            let mut body = lock_unpoisoned(&self.state.body);
            let limit = self.state.effective_max_body_bytes.load(Ordering::SeqCst);
            if bytes_read as usize > limit.saturating_sub(body.len()) {
                return Err(super::ResponseTooLargeError { limit_bytes: limit }.into());
            }
            body.extend_from_slice(std::slice::from_raw_parts(data, bytes_read as usize));
            #[cfg(test)]
            if let Some(probe) = &self.state.probe {
                lock_unpoisoned(&probe.counts).appended += bytes_read as usize;
            }
        }

        #[cfg(test)]
        let rc = match &self.state.probe {
            Some(probe) => probe.read(request, self.raw),
            None => ffi::Cronet_UrlRequest_Read(request, self.raw),
        };
        #[cfg(not(test))]
        let rc = ffi::Cronet_UrlRequest_Read(request, self.raw);
        if !read_error_retains_buffer_ownership(rc) {
            self.raw = std::ptr::null_mut();
        }
        if rc != ffi::RESULT_SUCCESS {
            return Err(read_failure());
        }
        Ok(())
    }
}

unsafe fn advance_read(state: &RequestState, buffer: ffi::Cronet_BufferPtr, bytes_read: u64) {
    let read = ReadBuffer { state, raw: buffer };
    if let Err(error) = read.submit(bytes_read) {
        // The lifetime lock and any caller-owned buffer have been dropped.
        *lock_unpoisoned(&state.local_error) = Some(error);
        cancel_state_request(state);
    }
}

unsafe fn finish_request(callback: ffi::Cronet_UrlRequestCallbackPtr) -> Box<RequestState> {
    let ctx = ffi::Cronet_UrlRequestCallback_GetClientContext(callback);
    let mut boxed = Box::from_raw(ctx as *mut RequestState);

    let cleanup = DeferredCleanup {
        #[cfg(test)]
        probe: boxed.probe.clone(),
        request: *lock_unpoisoned(&boxed.request),
        callback: *lock_unpoisoned(&boxed.callback),
    };

    #[cfg(test)]
    if let Some(probe) = &boxed.probe {
        lock_unpoisoned(&probe.counts).terminal_callbacks += 1;
    }

    let this_tid = std::thread::current().id();
    let immediate_cleanup = {
        let (lock, cvar) = &*boxed.active_request;
        let mut guard = lock_unpoisoned(lock);
        guard.handle = None;

        if guard.cancel_thread == Some(this_tid) {
            let in_flight = boxed.in_flight.take();
            guard.deferred_destroy = Some((cleanup, in_flight));
            None
        } else {
            while guard.cancel_thread.is_some() {
                guard = match cvar.wait(guard) {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
            Some(cleanup)
        }
    };

    if let Some(cleanup) = immediate_cleanup {
        destroy_native_handles(cleanup);
    }

    boxed
}

unsafe extern "C" fn on_succeeded(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    _request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
) {
    let boxed = finish_request(callback);
    let code = boxed.status_code.load(Ordering::SeqCst) as u16;
    let body = std::mem::take(&mut *lock_unpoisoned(&boxed.body));
    let final_url = std::mem::take(&mut *lock_unpoisoned(&boxed.final_url));
    let mut headers = std::mem::take(&mut *lock_unpoisoned(&boxed.headers));
    let chain = std::mem::take(&mut *lock_unpoisoned(&boxed.chain_evidence));
    headers.cache_evidence.merge_hop(&chain);
    complete(&boxed, Ok(headers.into_response(code, final_url, body)));
}

fn sanitize_cronet_error_detail(raw: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() && !last_space {
                if out.len() >= 256 {
                    break;
                }
                out.push(' ');
                last_space = true;
            }
        } else {
            if out.len() + ch.len_utf8() > 256 {
                break;
            }
            out.push(ch);
            last_space = false;
        }
    }
    out.trim_end().to_string()
}

fn format_cronet_error_message(
    code_name: &str,
    internal_code: i32,
    quic_code: i32,
    raw_message: Option<&str>,
    retryable: bool,
) -> String {
    let mut out = format!("cronet request failed [{code_name}]");
    let mut meta = Vec::new();
    if internal_code != 0 {
        meta.push(format!("net_error={internal_code}"));
    }
    if quic_code != 0 {
        meta.push(format!("quic_error={quic_code}"));
    }
    if retryable {
        meta.push("retryable=true".to_string());
    }
    if !meta.is_empty() {
        out.push_str(" (");
        out.push_str(&meta.join(", "));
        out.push(')');
    }
    if let Some(raw) = raw_message {
        let detail = sanitize_cronet_error_detail(raw);
        if !detail.is_empty() {
            out.push_str(": ");
            out.push_str(&detail);
        }
    }
    out
}

/// Chromium `net/base/net_error_list.h` certificate errors (`-200..=-219`,
/// excluding obsolete `-218` `ERR_SSL_OBSOLETE_VERSION` and unused gaps
/// `-209`/`-216`). Note that `Cronet_Error_internal_error_code_get` reports
/// Chromium `net::Error` values, distinct from `cronet_ffi::RESULT_*` API codes.
fn is_cronet_cert_error(internal_code: i32) -> bool {
    matches!(internal_code, -219 | -217 | -215..=-210 | -208..=-200)
}

fn cronet_error_kind(code: std::os::raw::c_int, internal_code: i32) -> TransportErrorKind {
    if is_cronet_cert_error(internal_code) {
        return TransportErrorKind::TlsCertificate;
    }
    match code {
        4 | 6 => TransportErrorKind::Timeout,
        _ => TransportErrorKind::Network,
    }
}

fn is_retryable_cronet_error(
    code: std::os::raw::c_int,
    internal_code: i32,
    immediately_retryable: bool,
) -> bool {
    if is_cronet_cert_error(internal_code) {
        return false;
    }
    immediately_retryable
        || matches!(code, 5 | 8 | 10)
        // -337 ERR_SPDY_PROTOCOL_ERROR, -324 ERR_EMPTY_RESPONSE, -103 ERR_CONNECTION_ABORTED,
        // -401 ERR_CACHE_WRITE_FAILURE (transient local Cronet cache fault).
        || matches!(internal_code, -337 | -324 | -103 | -401)
}

unsafe extern "C" fn on_failed(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    _request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
    error: ffi::Cronet_ErrorPtr,
) {
    let (msg, kind, retryable_err) = if error.is_null() {
        (
            format_cronet_error_message("ERROR_OTHER", 0, 0, None, false),
            TransportErrorKind::Network,
            false,
        )
    } else {
        let code = ffi::Cronet_Error_error_code_get(error);
        let internal_code = ffi::Cronet_Error_internal_error_code_get(error);
        let quic_code = ffi::Cronet_Error_quic_detailed_error_code_get(error);
        let immediately_retryable = ffi::Cronet_Error_immediately_retryable_get(error);
        let raw_message = cstr_to_string(ffi::Cronet_Error_message_get(error));
        let kind = cronet_error_kind(code, internal_code);
        let is_retryable = is_retryable_cronet_error(code, internal_code, immediately_retryable);
        (
            format_cronet_error_message(
                net_error_name(code),
                internal_code,
                quic_code,
                raw_message.as_deref(),
                immediately_retryable,
            ),
            kind,
            is_retryable,
        )
    };
    let boxed = finish_request(callback);
    complete(
        &boxed,
        Err(anyhow::Error::new(
            TransportError::new(kind, msg).with_retryable(retryable_err),
        )),
    );
}

fn net_error_name(code: std::os::raw::c_int) -> &'static str {
    match code {
        0 => "ERROR_CALLBACK",
        1 => "ERROR_HOSTNAME_NOT_RESOLVED",
        2 => "ERROR_INTERNET_DISCONNECTED",
        3 => "ERROR_NETWORK_CHANGED",
        4 => "ERROR_TIMED_OUT",
        5 => "ERROR_CONNECTION_CLOSED",
        6 => "ERROR_CONNECTION_TIMED_OUT",
        7 => "ERROR_CONNECTION_REFUSED",
        8 => "ERROR_CONNECTION_RESET",
        9 => "ERROR_ADDRESS_UNREACHABLE",
        10 => "ERROR_QUIC_PROTOCOL_FAILED",
        _ => "ERROR_OTHER",
    }
}

unsafe extern "C" fn on_canceled(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    _request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
) {
    let boxed = finish_request(callback);
    #[cfg(test)]
    if let Some(probe) = &boxed.probe {
        lock_unpoisoned(&probe.counts).canceled += 1;
    }
    let result = if let Some(redir) = lock_unpoisoned(&boxed.intercepted_redirect).take() {
        Ok(redir
            .headers
            .into_response(redir.status_code, redir.final_url, Vec::new()))
    } else {
        Err(anyhow::Error::new(TransportError::new(
            TransportErrorKind::Canceled,
            "cronet request canceled",
        )))
    };
    complete(&boxed, result);
}

/// `libcronet.a` names three AppKit symbols, all in the main-thread message pump. Chromium
/// builds that pump only on the main thread and pleb runs Cronet on its own threads, so the
/// code never executes. Defining the names here keeps AppKit, and the UI frameworks it
/// loads, out of every pleb process. A new AppKit reference in a later Cronet fails to link.
#[cfg(target_os = "macos")]
mod appkit_stub {
    #[unsafe(export_name = "NSApp")]
    static NS_APP: usize = 0;
    #[unsafe(export_name = "OBJC_CLASS_$_NSApplication")]
    static NS_APPLICATION: [usize; 5] = [0; 5];
    #[unsafe(export_name = "OBJC_CLASS_$_NSEvent")]
    static NS_EVENT: [usize; 5] = [0; 5];
}

#[cfg(test)]
mod read_probe {
    use super::*;

    #[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
    pub(super) enum Fault {
        #[default]
        None,
        BeforeTransfer,
        AfterTransfer,
    }

    #[derive(Debug, Default, Copy, Clone)]
    pub(super) struct Counts {
        pub accepted: usize,
        pub callbacks: usize,
        pub appended: usize,
        pub caller_releases: usize,
        pub buffer_destroyed: usize,
        pub terminal_callbacks: usize,
        pub handle_cleanups: usize,
        pub canceled: usize,
        pub gate_timeout: bool,
    }

    pub(super) struct Gate {
        pub arrived: oneshot::Sender<()>,
        pub resume: std::sync::mpsc::Receiver<()>,
    }

    #[derive(Default)]
    pub(super) struct Probe {
        pub counts: Mutex<Counts>,
        pub fault: Fault,
        pub second_callback: Mutex<Option<Gate>>,
        pub continued: tokio::sync::Notify,
    }

    struct Allocation {
        probe: Arc<Probe>,
        bytes: Box<[u8]>,
    }

    unsafe extern "C" fn on_destroy(
        callback: ffi::Cronet_BufferCallbackPtr,
        _buffer: ffi::Cronet_BufferPtr,
    ) {
        let context = ffi::Cronet_BufferCallback_GetClientContext(callback);
        let owned = Box::from_raw(context.cast::<Allocation>());
        ffi::Cronet_BufferCallback_Destroy(callback);
        drop(owned.bytes);
        lock_unpoisoned(&owned.probe.counts).buffer_destroyed += 1;
    }

    impl Probe {
        pub fn install(self, engine: &Engine) -> Arc<Self> {
            let probe = Arc::new(self);
            *lock_unpoisoned(&engine.next_read_probe) = Some(Arc::clone(&probe));
            probe
        }

        pub unsafe fn init_buffer(self: &Arc<Self>, buffer: ffi::Cronet_BufferPtr) {
            // Cronet owns the backing allocation until it invokes on_destroy
            // exactly once, including on a network-thread cancellation.
            let mut allocation = Box::new(Allocation {
                probe: Arc::clone(self),
                bytes: vec![0; READ_BUFFER_SIZE as usize].into_boxed_slice(),
            });
            let data = allocation.bytes.as_mut_ptr();
            let callback = ffi::Cronet_BufferCallback_CreateWith(on_destroy);
            ffi::Cronet_BufferCallback_SetClientContext(callback, Box::into_raw(allocation).cast());
            ffi::Cronet_Buffer_InitWithDataAndCallback(
                buffer,
                data.cast(),
                READ_BUFFER_SIZE,
                callback,
            );
        }

        pub fn on_callback(&self) {
            let second = {
                let mut counts = lock_unpoisoned(&self.counts);
                counts.callbacks += 1;
                counts.callbacks == 2
            };
            if second {
                if let Some(gate) = lock_unpoisoned(&self.second_callback).take() {
                    let _ = gate.arrived.send(());
                    if gate.resume.recv_timeout(Duration::from_secs(10)).is_err() {
                        lock_unpoisoned(&self.counts).gate_timeout = true;
                    }
                }
            }
        }

        pub unsafe fn read(
            &self,
            request: ffi::Cronet_UrlRequestPtr,
            buffer: ffi::Cronet_BufferPtr,
        ) -> std::os::raw::c_int {
            let continuation = lock_unpoisoned(&self.counts).accepted == 1;
            if continuation && self.fault == Fault::BeforeTransfer {
                return ffi::RESULT_ILLEGAL_STATE_UNEXPECTED_READ;
            }
            let rc = ffi::Cronet_UrlRequest_Read(request, buffer);
            if rc == ffi::RESULT_SUCCESS {
                lock_unpoisoned(&self.counts).accepted += 1;
                if continuation {
                    self.continued.notify_one();
                    if self.fault == Fault::AfterTransfer {
                        // Model an unrecognized non-validation failure only
                        // after a real Read has acquired the native buffer.
                        return -1;
                    }
                }
            }
            rc
        }

        pub fn snapshot(&self) -> Counts {
            *lock_unpoisoned(&self.counts)
        }

        pub async fn drained(self: &Arc<Self>, engine: &Engine) -> Counts {
            tokio::time::timeout(Duration::from_secs(5), async {
                while *lock_unpoisoned(&engine.in_flight.0) != 0 || Arc::strong_count(self) != 1 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("request did not drain: {:?}", self.snapshot()));
            let counts = self.snapshot();
            assert_eq!(counts.terminal_callbacks, 1);
            assert_eq!(counts.handle_cleanups, 1);
            assert_eq!(counts.buffer_destroyed, 1);
            assert!(!counts.gate_timeout);
            counts
        }
    }
}

#[cfg(test)]
mod tests {
    use super::read_probe::{Fault, Gate, Probe};
    use super::*;
    use crate::test_state::TempStateDir;
    use std::sync::atomic::AtomicBool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn write_plain_ok(socket: &mut tokio::net::TcpStream, body: &[u8]) {
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(hdr.as_bytes()).await;
        let _ = socket.write_all(body).await;
    }

    async fn write_redirect(socket: &mut tokio::net::TcpStream, loc: &str) {
        let hdr = format!(
            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = socket.write_all(hdr.as_bytes()).await;
    }

    async fn spawn_edge_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let drop_once_seen = Arc::new(AtomicBool::new(false));

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let drop_once_seen = Arc::clone(&drop_once_seen);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");

                    match path {
                        "/large" => write_plain_ok(&mut socket, &vec![b'x'; 64 * 1024]).await,
                        "/slow" => tokio::time::sleep(Duration::from_secs(5)).await,
                        "/ok" => write_plain_ok(&mut socket, b"redirect ok").await,
                        "/drop-once" => {
                            if !drop_once_seen.swap(true, Ordering::SeqCst) {
                                drop(socket);
                                return;
                            }
                            write_plain_ok(&mut socket, b"recovered after drop").await;
                        }
                        "/drop-always" => drop(socket),
                        "/redir-ok" => write_redirect(&mut socket, "/ok").await,
                        "/redir-imds" => {
                            write_redirect(&mut socket, "http://169.254.169.254/latest/meta-data/")
                                .await;
                        }
                        "/redir-localhost" => {
                            write_redirect(&mut socket, "http://localhost:1/internal").await;
                        }
                        _ => {
                            let _ = socket
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    }
                });
            }
        });

        format!("http://{}", addr)
    }

    #[tokio::test]
    async fn daemon_storage_stays_exclusive_until_last_native_callback_and_executor_exit() {
        late_callback_during_shutdown(false).await;
    }

    #[tokio::test]
    async fn cronet_queued_read_after_deadline_cannot_restart_request() {
        late_callback_during_shutdown(true).await;
    }

    async fn late_callback_during_shutdown(expire_deadline: bool) {
        const LIMIT: usize = 128 * 1024;
        let root = TempStateDir::new();
        let lock = crate::daemon::try_acquire_daemon_lock(root.path())
            .unwrap()
            .unwrap();
        let (storage, drained) = super::super::DaemonStorage::new(lock);
        let engine = Arc::new(Engine::new(&root.join("data"), "pleb-test").unwrap());
        engine.retain_daemon_storage(storage);

        let (arrived, paused) = oneshot::channel();
        let (resume, gate) = std::sync::mpsc::channel();
        let probe = Probe {
            second_callback: Mutex::new(Some(Gate {
                arrived,
                resume: gate,
            })),
            ..Probe::default()
        }
        .install(&engine);
        let url = url::Url::parse(&format!("{}/large", spawn_edge_server().await)).unwrap();
        let limiter = crate::politeness::OriginPoliteness::with_max_concurrent(1);
        let budget = Arc::new(tokio::sync::Semaphore::new(LIMIT));
        let permit = budget
            .clone()
            .acquire_many_owned(LIMIT as u32)
            .await
            .unwrap();
        let job = {
            let engine = Arc::clone(&engine);
            let url = url.clone();
            let limiter = limiter.clone();
            tokio::spawn(super::super::DAEMON_BODY_CAPACITY.scope(
                Some(Arc::new(permit)),
                async move {
                    engine
                        .get_with_request_options(CronetRequestOptions {
                            politeness: Some(&limiter),
                            url: url.as_str(),
                            headers: &[],
                            timeout: Duration::from_secs(15),
                            limits: super::super::BodySizeLimits {
                                base: LIMIT,
                                pdf: None,
                            },
                            disable_redirects: false,
                            require_public_capture_headers: false,
                            named_host: None,
                        })
                        .await
                },
            ))
        };
        tokio::time::timeout(Duration::from_secs(5), paused)
            .await
            .unwrap()
            .unwrap();
        let before = probe.snapshot();
        assert!(before.appended > 0);
        assert_eq!(before.accepted, 2);
        assert_eq!(before.callbacks, 2);
        if expire_deadline {
            // Freeze time only after the socket and callback are both live.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(16)).await;
            let err = job.await.unwrap().unwrap_err();
            tokio::time::resume();
            assert_eq!(
                err.downcast_ref::<TransportError>().unwrap().kind,
                TransportErrorKind::Timeout
            );
        } else {
            job.abort();
            assert!(job.await.unwrap_err().is_cancelled());
        }
        // The task-local owner is gone. Only the in-flight native request
        // now holds the partial response and both reservations.
        let in_flight = Arc::clone(&engine.in_flight);
        assert_eq!(*lock_unpoisoned(&in_flight.0), 1);
        assert_eq!(budget.available_permits(), 0);
        assert_eq!(probe.snapshot().buffer_destroyed, 0);
        let (start, started) = oneshot::channel();
        let cleanup = tokio::task::spawn_blocking(move || {
            start.send(()).unwrap();
            drop(engine);
        });
        started.await.unwrap();
        tokio::select! {
            _ = drained.closed() => panic!("daemon lock released while callback paused"),
            _ = limiter.acquire_hop(&url) => panic!("origin released while callback paused"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        assert!(crate::daemon::try_acquire_daemon_lock(root.path())
            .unwrap()
            .is_none());
        assert!(crate::context::clear_state_dir(root.path()).is_err());
        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), cleanup)
            .await
            .unwrap()
            .unwrap();
        let after = probe.snapshot();
        assert!(!after.gate_timeout);
        assert_eq!(after.appended, before.appended);
        assert_eq!(after.accepted, before.accepted);
        assert_eq!(after.callbacks, 2);
        assert_eq!(after.caller_releases, 1);
        assert_eq!(after.buffer_destroyed, 1);
        assert_eq!(after.terminal_callbacks, 1);
        assert_eq!(after.handle_cleanups, 1);
        assert_eq!(after.canceled, 1);
        assert_eq!(Arc::strong_count(&probe), 1);
        assert_eq!(*lock_unpoisoned(&in_flight.0), 0);
        assert_eq!(budget.available_permits(), LIMIT);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), limiter.acquire_hop(&url))
                .await
                .unwrap()
                .is_some()
        );
        tokio::time::timeout(Duration::from_secs(1), drained.closed())
            .await
            .unwrap();
        assert!(crate::daemon::try_acquire_daemon_lock(root.path())
            .unwrap()
            .is_none());
        drop(drained);
        assert!(crate::daemon::try_acquire_daemon_lock(root.path())
            .unwrap()
            .is_some());
        crate::context::clear_state_dir(root.path()).unwrap();
    }

    // Supply a single byte, then withhold the rest until a continuation
    // actually reaches Cronet. No packet timing or TCP coalescing assumptions.
    async fn partial_server() -> (
        String,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<TcpListener>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/partial", listener.local_addr().unwrap());
        let (close, release) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let mut len = 0;
            while !request[..len].ends_with(b"\r\n\r\n") {
                let n = socket.read(&mut request[len..]).await.unwrap();
                assert!(n > 0);
                len += n;
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 32768\r\nConnection: close\r\n\r\nx").await.unwrap();
            let _ = release.await;
            drop(socket);
            listener
        });
        (url, close, server)
    }

    fn assert_no_replay(listener: TcpListener) {
        // The one-shot server left its listener open but never accepted a
        // second request. Check the kernel backlog without a timing window.
        assert_eq!(
            listener.into_std().unwrap().accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn cronet_continuation_read_failure_returns_no_prefix_and_releases_request() {
        let engine = Engine::new_ephemeral("pleb-test").unwrap();
        for fault in [Fault::BeforeTransfer, Fault::AfterTransfer] {
            let (url, close, server) = partial_server().await;
            let probe = Probe {
                fault,
                ..Probe::default()
            }
            .install(&engine);
            let err = engine
                .get(&url, &[], Duration::from_secs(5), 131072)
                .await
                .expect_err("partial body must not be published or replayed");
            let typed = err.downcast_ref::<TransportError>().unwrap();
            assert_eq!(typed.kind, TransportErrorKind::Network);
            assert!(!typed.retryable);
            let counts = probe.drained(&engine).await;
            assert_eq!(counts.canceled, 1);
            assert_eq!(counts.callbacks, 1);
            assert_eq!(counts.appended, 1);
            assert_eq!(
                counts.accepted,
                if fault == Fault::BeforeTransfer { 1 } else { 2 }
            );
            assert_eq!(
                counts.caller_releases,
                usize::from(fault == Fault::BeforeTransfer)
            );
            close.send(()).unwrap();
            assert_no_replay(server.await.unwrap());
        }
        let base = spawn_edge_server().await;
        let probe = Probe::default().install(&engine);
        let ok = engine
            .get(&format!("{base}/ok"), &[], Duration::from_secs(5), 65536)
            .await
            .unwrap();
        assert_eq!(ok.body, b"redirect ok");
        let counts = probe.drained(&engine).await;
        assert_eq!(counts.appended, ok.body.len());
        assert_eq!(counts.caller_releases, 0);
        assert_eq!(counts.canceled, 0);
    }

    #[tokio::test]
    async fn cronet_truncated_response_discards_a_real_partial_body() {
        let (url, close, server) = partial_server().await;
        let engine = Engine::new_ephemeral("pleb-test").unwrap();
        let probe = Probe::default().install(&engine);
        let request = engine.get(&url, &[], Duration::from_secs(5), 131072);
        let close_after_read = async {
            tokio::time::timeout(Duration::from_secs(3), probe.continued.notified())
                .await
                .unwrap();
            assert_eq!(probe.snapshot().appended, 1);
            close.send(()).unwrap();
            server.await.unwrap()
        };
        let (outcome, listener) = tokio::join!(request, close_after_read);
        assert_no_replay(listener);
        let err = outcome.expect_err("a truncated body must never be returned as success");
        let typed = err.downcast_ref::<TransportError>().unwrap();
        assert_eq!(typed.kind, TransportErrorKind::Network);
        assert!(!typed.retryable);
        let counts = probe.drained(&engine).await;
        assert_eq!(counts.accepted, 2);
        assert_eq!(counts.callbacks, 1);
        assert_eq!(counts.appended, 1);
        assert_eq!(counts.caller_releases, 0);
        assert_eq!(counts.canceled, 0);
    }

    #[tokio::test]
    async fn cronet_enforces_max_body_bytes_and_handles_timeout_cancel_on_drop() {
        let base = spawn_edge_server().await;
        let storage = TempStateDir::new();
        let engine = Engine::new(storage.path(), "pleb-test").expect("cronet engine should start");

        let probe = Probe::default().install(&engine);
        let err_large = engine
            .get(&format!("{base}/large"), &[], Duration::from_secs(5), 1024)
            .await
            .expect_err("64 KiB payload should exceed 1024 byte limit");
        assert!(
            err_large.is::<crate::transport::ResponseTooLargeError>(),
            "expected ResponseTooLargeError, got: {err_large}"
        );

        let counts = probe.drained(&engine).await;
        assert_eq!(counts.caller_releases, 1);
        assert_eq!(counts.canceled, 1);
        assert!(counts.appended <= 1024);

        let err_slow = engine
            .get(
                &format!("{base}/slow"),
                &[],
                Duration::from_millis(150),
                65536,
            )
            .await
            .expect_err("slow endpoint should time out");
        let slow_te = err_slow
            .downcast_ref::<TransportError>()
            .expect("slow endpoint error must be a structured TransportError");
        assert_eq!(slow_te.kind, TransportErrorKind::Timeout);

        let ok_redir = engine
            .get(
                &format!("{base}/redir-ok"),
                &[],
                Duration::from_secs(5),
                65536,
            )
            .await
            .expect("same-host local redirect should succeed");
        assert_eq!(ok_redir.status, 200);
        assert_eq!(ok_redir.body, b"redirect ok");

        for path in ["/redir-imds", "/redir-localhost"] {
            let err = engine
                .get(&format!("{base}{path}"), &[], Duration::from_secs(5), 65536)
                .await
                .err()
                .unwrap_or_else(|| panic!("{path} redirect must be blocked"));
            let te = err
                .downcast_ref::<TransportError>()
                .expect("blocked redirect must return a structured TransportError");
            assert_eq!(te.kind, TransportErrorKind::RedirectBlocked);
        }

        let recovered = engine
            .get(
                &format!("{base}/drop-once"),
                &[],
                Duration::from_secs(5),
                65536,
            )
            .await
            .expect("transient connection drop should recover on 1x retry");
        assert_eq!(recovered.status, 200);
        assert_eq!(recovered.body, b"recovered after drop");

        let err_drop = engine
            .get(
                &format!("{base}/drop-always"),
                &[],
                Duration::from_secs(5),
                65536,
            )
            .await
            .expect_err("persistent drop should fail with TransportError");
        let drop_te = err_drop
            .downcast_ref::<TransportError>()
            .expect("persistent drop must return TransportError");
        assert_eq!(drop_te.kind, TransportErrorKind::Network);
        assert!(
            drop_te.message.contains("cronet request failed [")
                && drop_te.message.contains("net_error=-"),
            "expected enriched Cronet error details, got: {}",
            drop_te.message
        );

        drop(engine);
    }

    #[test]
    fn cronet_error_formatting_and_retry_classification() {
        assert!(is_retryable_cronet_error(11, -337, false));
        assert!(is_retryable_cronet_error(5, 0, false));
        assert!(is_retryable_cronet_error(11, 0, true));
        assert!(!is_retryable_cronet_error(1, -105, false));

        let msg = format_cronet_error_message(
            "ERROR_OTHER",
            -337,
            0,
            Some("net::ERR_HTTP2_PROTOCOL_ERROR\n\textra"),
            false,
        );
        assert_eq!(
            msg,
            "cronet request failed [ERROR_OTHER] (net_error=-337): net::ERR_HTTP2_PROTOCOL_ERROR extra"
        );

        for cert_code in [
            -200, -201, -202, -203, -204, -205, -206, -207, -208, -210, -211, -212, -213, -214,
            -215, -217, -219,
        ] {
            assert_eq!(
                cronet_error_kind(11, cert_code),
                TransportErrorKind::TlsCertificate,
                "cert code {cert_code} must map to TlsCertificate"
            );
            assert_eq!(
                cronet_error_kind(4, cert_code),
                TransportErrorKind::TlsCertificate
            );
            assert!(
                !is_retryable_cronet_error(5, cert_code, true),
                "cert code {cert_code} must never be retryable"
            );
        }
        for non_cert_code in [0, -103, -105, -209, -216, -218, -220, -324, -337] {
            assert_ne!(
                cronet_error_kind(11, non_cert_code),
                TransportErrorKind::TlsCertificate,
                "non-cert code {non_cert_code} must not map to TlsCertificate"
            );
        }
    }

    #[tokio::test]
    async fn cronet_loopback_tls_certificate_errors_fail_closed_without_retry() {
        use super::super::tls_test_certs;
        use std::sync::atomic::AtomicUsize;

        let (self_cert, self_key) = tls_test_certs::make_self_signed_leaf(&[127, 0, 0, 1]);
        let untrusted = tls_test_certs::make_chain(
            b"pleb-cronet-untrusted-root",
            Some(b"pleb-cronet-inter"),
            &[127, 0, 0, 1],
            None,
            b"200101000000Z",
            b"491231235959Z",
        );
        let expired = tls_test_certs::make_chain(
            b"pleb-cronet-expired-root",
            None,
            &[127, 0, 0, 1],
            None,
            b"200101000000Z",
            b"200102000000Z",
        );
        let wrong_san = tls_test_certs::make_chain(
            b"pleb-cronet-wrong-san-root",
            None,
            &[192, 0, 2, 1],
            Some(b"wrong.example"),
            b"200101000000Z",
            b"491231235959Z",
        );

        let engine = Engine::new_ephemeral("pleb-test").unwrap();
        for (label, certs, key) in [
            ("self-signed", vec![self_cert], self_key),
            (
                "missing-intermediate",
                vec![untrusted.leaf_cert.clone()],
                untrusted.leaf_key_pkcs8.clone(),
            ),
            (
                "untrusted-root",
                vec![untrusted.leaf_cert, untrusted.intermediate_cert.unwrap()],
                untrusted.leaf_key_pkcs8,
            ),
            ("expired", vec![expired.leaf_cert], expired.leaf_key_pkcs8),
            (
                "wrong-hostname",
                vec![wrong_san.leaf_cert],
                wrong_san.leaf_key_pkcs8,
            ),
        ] {
            let acceptor = tls_test_certs::acceptor(certs, key);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_c = Arc::clone(&attempts);
            let server = tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    attempts_c.fetch_add(1, Ordering::SeqCst);
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let _ = acceptor.accept(tcp).await;
                    });
                }
            });

            let err = engine
                .get(
                    &format!("https://{addr}/doc"),
                    &[],
                    Duration::from_secs(5),
                    65536,
                )
                .await
                .expect_err(&format!("{label} cert must fail closed"));
            let te = err
                .downcast_ref::<TransportError>()
                .expect("TLS cert failure must be TransportError");
            assert_eq!(
                te.kind,
                TransportErrorKind::TlsCertificate,
                "{label}: got {te:?}"
            );
            assert!(!te.retryable, "{label}: must not be retryable");
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                1,
                "{label}: must not retry TLS cert failure"
            );
            server.abort();
        }
        drop(engine);
    }

    #[tokio::test]
    async fn cronet_ephemeral_engine_isolation_set_cookies_and_shutdown_stress() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let seen_cookie = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("cookie:"))
                        .unwrap_or("NONE");

                    match path {
                        "/set" => {
                            let resp = "HTTP/1.1 200 OK\r\n\
                                Set-Cookie: a=1; Path=/\r\n\
                                Set-Cookie: b=2; Path=/; HttpOnly\r\n\
                                Content-Type: text/plain\r\n\
                                Content-Length: 2\r\n\
                                Connection: close\r\n\r\nok";
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                        "/echo" => {
                            let body = seen_cookie.as_bytes();
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = socket.write_all(hdr.as_bytes()).await;
                            let _ = socket.write_all(body).await;
                        }
                        "/slow" => tokio::time::sleep(Duration::from_secs(5)).await,
                        _ => write_plain_ok(&mut socket, b"ok").await,
                    }
                });
            }
        });

        let base = format!("http://{addr}");

        // Engine 1 receives two Set-Cookie headers; they must be captured
        // separately and NEVER replayed implicitly on a subsequent request.
        let engine1 = Engine::new_ephemeral("pleb-test").unwrap();
        let set_resp = engine1
            .get_with_redirects(
                &format!("{base}/set"),
                &[],
                Duration::from_secs(5),
                65536,
                true,
            )
            .await
            .unwrap();
        assert_eq!(set_resp.set_cookies.len(), 2);
        assert!(set_resp.set_cookies[0].starts_with("a=1"));
        assert!(set_resp.set_cookies[1].starts_with("b=2"));

        let echo_none = engine1
            .get_with_redirects(
                &format!("{base}/echo"),
                &[],
                Duration::from_secs(5),
                65536,
                true,
            )
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&echo_none.body), "NONE");

        // Explicit Cookie header arrives cleanly.
        let echo_explicit = engine1
            .get_with_redirects(
                &format!("{base}/echo"),
                &[("Cookie", "sid=explicit_1".to_string())],
                Duration::from_secs(5),
                65536,
                true,
            )
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&echo_explicit.body)
            .eq_ignore_ascii_case("cookie: sid=explicit_1"));

        // Second independent ephemeral engine sees zero ambient cookies.
        let engine2 = Engine::new_ephemeral("pleb-test").unwrap();
        let echo_e2 = engine2
            .get_with_redirects(
                &format!("{base}/echo"),
                &[],
                Duration::from_secs(5),
                65536,
                true,
            )
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&echo_e2.body), "NONE");

        drop(engine1);
        drop(engine2);

        // Repeated ephemeral creation + timeout/cancel + clean shutdown stress.
        for _ in 0..4 {
            let eng = Engine::new_ephemeral("pleb-test").unwrap();
            let err = eng
                .get_with_redirects(
                    &format!("{base}/slow"),
                    &[],
                    Duration::from_millis(80),
                    65536,
                    true,
                )
                .await
                .expect_err("slow request must time out");
            assert_eq!(
                err.downcast_ref::<TransportError>().unwrap().kind,
                TransportErrorKind::Timeout
            );
            drop(eng);
        }
    }

    #[tokio::test]
    async fn cronet_redirect_to_a_name_is_followed_only_where_it_may_lead() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                log.lock().unwrap().push(path.to_string());
                match path.strip_prefix("/to/") {
                    Some(host) => {
                        write_redirect(&mut socket, &format!("http://{host}:{port}/end")).await
                    }
                    None => write_plain_ok(&mut socket, b"end").await,
                }
            }
        });
        // Every name reaches the listener, so only the check can stop a request.
        let options =
            c"{\"HostResolverRules\":{\"host_resolver_rules\":\"MAP *.lookup.test 127.0.0.1\"}}";
        let engine = Engine::build(None, "pleb-test", Some(options)).unwrap();
        for (from, to, follows) in [
            ("public-a", "public-b", true),
            ("public-a", "loopback-b", false),
            ("public-a", "private-b", false),
            ("loopback-a", "loopback-b", true),
            ("private-a", "loopback-b", false),
        ] {
            seen.lock().unwrap().clear();
            let url = format!("http://{from}.lookup.test:{port}/to/{to}.lookup.test");
            let result = engine.get(&url, &[], Duration::from_secs(10), 1024).await;
            assert_eq!(
                seen.lock().unwrap().len(),
                1 + usize::from(follows),
                "{url}"
            );
            match result {
                Ok(response) => {
                    assert!(follows, "{url}");
                    assert_eq!(response.body, b"end");
                    assert_eq!(
                        response.final_url,
                        format!("http://{to}.lookup.test:{port}/end")
                    );
                }
                Err(err) => {
                    assert!(!follows, "{url}: {err}");
                    assert_eq!(
                        super::super::transport_error_kind(&err),
                        Some(TransportErrorKind::RedirectBlocked)
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn cronet_public_capture_defers_429_no_store_and_propagates_incomplete_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let oversized_cc = format!("public, max-age=60, ext={}, no-store", "a".repeat(600));
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let cc = oversized_cc.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let reply = match path {
                        "/challenge-429" => {
                            let body = "<html><body>Verify you are human. Complete the challenge below.</body></html>";
                            format!(
                                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/no-store-200" => {
                            let body = "secret";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        "/redir-incomplete" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: /final\r\nSet-Cookie: sid=1\r\nCache-Control: {cc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        "/final" => {
                            "HTTP/1.1 200 OK\r\nCache-Control: private, max-age=60\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        let eng = Engine::new_ephemeral("pleb-test").unwrap();

        // 1. 429 + Cache-Control: no-store defers refusal so bounded body returns for challenge checks.
        let limits = crate::transport::BodySizeLimits {
            base: 65536,
            pdf: None,
        };
        let resp_429 = eng
            .get_with_request_options(CronetRequestOptions {
                politeness: None,
                url: &format!("http://{addr}/challenge-429"),
                headers: &[],
                timeout: Duration::from_secs(5),
                limits,
                disable_redirects: true,
                require_public_capture_headers: true,
                named_host: None,
            })
            .await
            .expect("429 + no-store must defer public capture refusal for body inspection");
        assert_eq!(resp_429.status, 429);
        assert!(String::from_utf8_lossy(&resp_429.body).contains("Verify you are human"));
        assert_eq!(
            resp_429.cache_evidence.first_refusal,
            Some(PublicCaptureRefusal::NoStore)
        );

        // 2. 200 + Cache-Control: no-store still cancels early with PublicCaptureDisallowedError.
        let err_200 = eng
            .get_with_request_options(CronetRequestOptions {
                politeness: None,
                url: &format!("http://{addr}/no-store-200"),
                headers: &[],
                timeout: Duration::from_secs(5),
                limits,
                disable_redirects: true,
                require_public_capture_headers: true,
                named_host: None,
            })
            .await
            .expect_err("200 + no-store must cancel immediately");
        assert!(err_200.is::<PublicCaptureDisallowedError>());

        // 3. Intermediate redirect hop with oversized Cache-Control preserves cache_evidence_complete=false.
        let resp_redir = eng
            .get_with_redirects(
                &format!("http://{addr}/redir-incomplete"),
                &[],
                Duration::from_secs(5),
                65536,
                false,
            )
            .await
            .expect("redirect must succeed");
        assert_eq!(resp_redir.status, 200);
        assert!(!resp_redir.cache_evidence.cache_evidence_complete);

        drop(eng);
        server.abort();
    }

    #[test]
    fn cache_write_failure_is_retryable_while_cert_errors_stay_non_retryable() {
        assert!(is_retryable_cronet_error(0, -401, false));
        assert!(!is_retryable_cronet_error(0, -200, false));
    }
}
