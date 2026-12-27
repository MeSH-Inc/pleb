use anyhow::{bail, Result};
use std::ffi::{CStr, CString};
use std::os::raw::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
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
    fail_next_continuation: AtomicBool,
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
                ffi::Cronet_EngineParams_http_cache_mode_set(params, ffi::HTTP_CACHE_MODE_DISK);
                ffi::Cronet_EngineParams_http_cache_max_size_set(params, 50 * 1024 * 1024);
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
                fail_next_continuation: AtomicBool::new(false),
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

            let outcome = tokio::time::timeout(remaining, rx).await;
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
                    let retryable = err
                        .downcast_ref::<TransportError>()
                        .is_some_and(|te| te.retryable);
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
            _origin: ctx.origin,
            _capacity: super::daemon_body_capacity(),
            body: Mutex::new(Vec::new()),
            limits: req.limits,
            effective_max_body_bytes: std::sync::atomic::AtomicUsize::new(req.limits.base),
            disable_redirects: req.disable_redirects,
            require_public_capture_headers: req.require_public_capture_headers,
            first_refusal: ctx.first_refusal,
            overflowed: AtomicBool::new(false),
            read_failed: AtomicBool::new(false),
            #[cfg(test)]
            fail_continuation: self.fail_next_continuation.swap(false, Ordering::SeqCst),
            chain_evidence: Mutex::new(chain_evidence),
            redirect_error: Arc::new(Mutex::new(None)),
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
                std::mem::forget(storage._lock);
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
    destroy_native_handles(DeferredCleanup { request, callback });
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
    _capacity: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    _origin: Option<crate::politeness::OriginPermit>,
    body: Mutex<Vec<u8>>,
    limits: super::BodySizeLimits,
    effective_max_body_bytes: std::sync::atomic::AtomicUsize,
    disable_redirects: bool,
    require_public_capture_headers: bool,
    first_refusal: Arc<Mutex<Option<PublicCaptureDisallowedError>>>,
    overflowed: AtomicBool,
    read_failed: AtomicBool,
    #[cfg(test)]
    fail_continuation: bool,
    chain_evidence: Mutex<super::HttpCacheEvidence>,
    redirect_error: Arc<Mutex<Option<anyhow::Error>>>,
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

/// Looks up the redirect's host off the executor thread, which every request shares, and then
/// follows the redirect or cancels the request.
fn follow_after_check(state: &RequestState, target: url::Url) {
    let active_request = Arc::clone(&state.active_request);
    let redirect_error = Arc::clone(&state.redirect_error);
    let named_host = state.named_host.clone();
    let deadline = state.deadline;
    // The request may end during the lookup, so the task must not hold on to `state`.
    state.runtime.spawn(async move {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let error = match super::destination::check(&target, &named_host, remaining).await {
            Err(error) => error,
            Ok(_) => {
                // A request with a handle is alive, and it cannot be destroyed while the lock is
                // held. Following only posts work to the network thread.
                let inner = lock_unpoisoned(&active_request.0);
                let Some(handle) = &inner.handle else {
                    return;
                };
                let result = unsafe { ffi::Cronet_UrlRequest_FollowRedirect(handle.0) };
                if result == ffi::RESULT_SUCCESS {
                    return;
                }
                anyhow::anyhow!("Cronet FollowRedirect failed: result={result}")
            }
        };
        *lock_unpoisoned(&redirect_error) = Some(error);
        cancel_active_request(&active_request);
    });
}

unsafe extern "C" fn on_redirect_received(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    request: ffi::Cronet_UrlRequestPtr,
    info: ffi::Cronet_UrlResponseInfoPtr,
    new_location: ffi::Cronet_String,
) {
    with_state(callback, |state| {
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
            *lock_unpoisoned(&state.redirect_error) =
                Some(anyhow::Error::new(TransportError::new(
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
        let follow_res = ffi::Cronet_UrlRequest_FollowRedirect(request);
        if follow_res != ffi::RESULT_SUCCESS {
            complete(
                state,
                Err(anyhow::anyhow!(
                    "Cronet FollowRedirect failed: result={follow_res}"
                )),
            );
            cancel_state_request(state);
        }
    });
}

unsafe extern "C" fn on_response_started(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    request: ffi::Cronet_UrlRequestPtr,
    info: ffi::Cronet_UrlResponseInfoPtr,
) {
    with_state(callback, |state| {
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
        ffi::Cronet_Buffer_InitWithAlloc(buffer, READ_BUFFER_SIZE);
        // Only reclaim `buffer` when Cronet returns a pre-wrap validation error
        // (ILLEGAL_ARGUMENT or ILLEGAL_STATE / ILLEGAL_STATE_UNEXPECTED_READ),
        // leaving ownership with the caller.
        let rc = ffi::Cronet_UrlRequest_Read(request, buffer);
        if rc != ffi::RESULT_SUCCESS {
            if read_error_retains_buffer_ownership(rc) {
                ffi::Cronet_Buffer_Destroy(buffer);
            }
            state.read_failed.store(true, Ordering::SeqCst);
            cancel_state_request(state);
        }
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
    request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
    buffer: ffi::Cronet_BufferPtr,
    bytes_read: u64,
) {
    with_state(callback, |state| {
        if bytes_read > 0 {
            let exceeded = {
                let mut body = lock_unpoisoned(&state.body);
                let next_len = body.len().saturating_add(bytes_read as usize);
                let limit = state.effective_max_body_bytes.load(Ordering::SeqCst);
                if next_len > limit {
                    true
                } else {
                    let data_ptr = ffi::Cronet_Buffer_GetData(buffer) as *const u8;
                    let slice = std::slice::from_raw_parts(data_ptr, bytes_read as usize);
                    body.extend_from_slice(slice);
                    false
                }
            };
            if exceeded {
                state.overflowed.store(true, Ordering::SeqCst);
                ffi::Cronet_Buffer_Destroy(buffer);
                cancel_state_request(state);
                return;
            }
        }

        // Reuse the existing allocated buffer directly; Cronet takes ownership on
        // RESULT_SUCCESS. Reclaim only on pre-wrap error codes and terminate.
        #[cfg(test)]
        let rc = if state.fail_continuation {
            ffi::RESULT_ILLEGAL_STATE_UNEXPECTED_READ
        } else {
            ffi::Cronet_UrlRequest_Read(request, buffer)
        };
        #[cfg(not(test))]
        let rc = ffi::Cronet_UrlRequest_Read(request, buffer);
        if rc != ffi::RESULT_SUCCESS {
            if read_error_retains_buffer_ownership(rc) {
                ffi::Cronet_Buffer_Destroy(buffer);
            }
            state.read_failed.store(true, Ordering::SeqCst);
            cancel_state_request(state);
        }
    });
}

unsafe fn finish_request(callback: ffi::Cronet_UrlRequestCallbackPtr) -> Box<RequestState> {
    let ctx = ffi::Cronet_UrlRequestCallback_GetClientContext(callback);
    let mut boxed = Box::from_raw(ctx as *mut RequestState);

    let cleanup = DeferredCleanup {
        request: *lock_unpoisoned(&boxed.request),
        callback: *lock_unpoisoned(&boxed.callback),
    };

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

fn is_retryable_cronet_error(
    code: std::os::raw::c_int,
    internal_code: i32,
    immediately_retryable: bool,
) -> bool {
    immediately_retryable
        || matches!(code, 5 | 8 | 10)
        || matches!(internal_code, -337 | -324 | -103)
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
        let kind = match code {
            4 | 6 => TransportErrorKind::Timeout,
            _ => TransportErrorKind::Network,
        };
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
    let result = if let Some(redir) = lock_unpoisoned(&boxed.intercepted_redirect).take() {
        Ok(redir
            .headers
            .into_response(redir.status_code, redir.final_url, Vec::new()))
    } else if let Some(error) = lock_unpoisoned(&boxed.redirect_error).take() {
        Err(error)
    } else if boxed.overflowed.load(Ordering::SeqCst) {
        Err(anyhow::Error::new(super::ResponseTooLargeError {
            limit_bytes: boxed.effective_max_body_bytes.load(Ordering::SeqCst),
        }))
    } else if boxed.read_failed.load(Ordering::SeqCst) {
        Err(anyhow::Error::new(TransportError::new(
            TransportErrorKind::Network,
            "cronet read call failed",
        )))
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
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn temp_storage(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pleb-cronet-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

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
        let root = std::path::PathBuf::from(format!("/tmp/pleb-t-{}-2478", std::process::id()));
        crate::fs_private::ensure_private_dir(&root).unwrap();
        let lock = crate::daemon::try_acquire_daemon_lock(&root)
            .unwrap()
            .unwrap();
        let (storage, drained) = super::super::DaemonStorage::new(lock);
        let engine = Arc::new(Engine::new(&root.join("data"), "pleb-test").unwrap());
        engine.retain_daemon_storage(storage);
        let callback = InFlightGuard::new(&engine.in_flight);
        let last_owner = Arc::clone(&engine);
        drop(engine);
        assert!(crate::daemon::try_acquire_daemon_lock(&root)
            .unwrap()
            .is_none());
        assert!(crate::context::clear_state_dir(&root).is_err());
        let (start, started) = tokio::sync::oneshot::channel();
        let cleanup = tokio::task::spawn_blocking(move || {
            start.send(()).unwrap();
            drop(last_owner);
        });
        started.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), drained.closed())
                .await
                .is_err()
        );
        assert!(crate::daemon::try_acquire_daemon_lock(&root)
            .unwrap()
            .is_none());
        assert!(crate::context::clear_state_dir(&root).is_err());
        drop(callback);
        tokio::time::timeout(Duration::from_secs(5), cleanup)
            .await
            .unwrap()
            .unwrap();
        assert!(drained.is_closed());
        assert!(crate::daemon::try_acquire_daemon_lock(&root)
            .unwrap()
            .is_some());
        crate::context::clear_state_dir(&root).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn cronet_continuation_read_failure_returns_no_prefix_and_releases_request() {
        let base = spawn_edge_server().await;
        let engine = Engine::new_ephemeral("pleb-test").unwrap();
        engine.fail_next_continuation.store(true, Ordering::SeqCst);
        let err = engine
            .get(
                &format!("{base}/large"),
                &[],
                Duration::from_secs(3),
                131072,
            )
            .await
            .expect_err("partial body must not be published or replayed");
        let typed = err.downcast_ref::<TransportError>().unwrap();
        assert_eq!(typed.kind, TransportErrorKind::Network);
        assert!(!typed.retryable);
        let ok = engine
            .get(&format!("{base}/ok"), &[], Duration::from_secs(3), 65536)
            .await
            .unwrap();
        assert_eq!(ok.body, b"redirect ok");
        let (lock, signal) = &*engine.in_flight;
        let (remaining, _) = signal
            .wait_timeout_while(lock_unpoisoned(lock), Duration::from_secs(1), |n| *n > 0)
            .unwrap();
        assert_eq!(*remaining, 0);
    }

    #[tokio::test]
    async fn cronet_enforces_max_body_bytes_and_handles_timeout_cancel_on_drop() {
        let base = spawn_edge_server().await;
        let storage = temp_storage("edge");

        let engine = Engine::new(&storage, "pleb-test").expect("cronet engine should start");

        let err_large = engine
            .get(&format!("{base}/large"), &[], Duration::from_secs(5), 1024)
            .await
            .expect_err("64 KiB payload should exceed 1024 byte limit");
        assert!(
            err_large.is::<crate::transport::ResponseTooLargeError>(),
            "expected ResponseTooLargeError, got: {err_large}"
        );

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
        let _ = std::fs::remove_dir_all(&storage);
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
}
