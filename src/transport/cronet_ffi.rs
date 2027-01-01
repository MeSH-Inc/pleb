#![allow(non_camel_case_types, dead_code)]
use std::os::raw::{c_char, c_int, c_void};

pub type Cronet_EnginePtr = *mut c_void;
pub type Cronet_EngineParamsPtr = *mut c_void;
pub type Cronet_UrlRequestPtr = *mut c_void;
pub type Cronet_UrlRequestParamsPtr = *mut c_void;
pub type Cronet_UrlRequestCallbackPtr = *mut c_void;
pub type Cronet_UrlResponseInfoPtr = *mut c_void;
pub type Cronet_ExecutorPtr = *mut c_void;
pub type Cronet_RunnablePtr = *mut c_void;
pub type Cronet_BufferPtr = *mut c_void;
pub type Cronet_HttpHeaderPtr = *mut c_void;
pub type Cronet_ErrorPtr = *mut c_void;
pub type Cronet_ClientContext = *mut c_void;
pub type Cronet_String = *const c_char;

pub const RESULT_SUCCESS: c_int = 0;
pub const RESULT_ILLEGAL_ARGUMENT: c_int = -100;
pub const RESULT_ILLEGAL_STATE: c_int = -200;
pub const RESULT_ILLEGAL_STATE_UNEXPECTED_READ: c_int = -204;
pub const HTTP_CACHE_MODE_DISABLED: c_int = 0;
pub const HTTP_CACHE_MODE_DISK_NO_HTTP: c_int = 2;
pub const HTTP_CACHE_MODE_DISK: c_int = 3;

pub type ExecuteFunc = unsafe extern "C" fn(Cronet_ExecutorPtr, Cronet_RunnablePtr);
pub type OnRedirectReceivedFunc = unsafe extern "C" fn(
    Cronet_UrlRequestCallbackPtr,
    Cronet_UrlRequestPtr,
    Cronet_UrlResponseInfoPtr,
    Cronet_String,
);
pub type OnResponseStartedFunc = unsafe extern "C" fn(
    Cronet_UrlRequestCallbackPtr,
    Cronet_UrlRequestPtr,
    Cronet_UrlResponseInfoPtr,
);
pub type OnReadCompletedFunc = unsafe extern "C" fn(
    Cronet_UrlRequestCallbackPtr,
    Cronet_UrlRequestPtr,
    Cronet_UrlResponseInfoPtr,
    Cronet_BufferPtr,
    u64,
);
pub type OnSucceededFunc = unsafe extern "C" fn(
    Cronet_UrlRequestCallbackPtr,
    Cronet_UrlRequestPtr,
    Cronet_UrlResponseInfoPtr,
);
pub type OnFailedFunc = unsafe extern "C" fn(
    Cronet_UrlRequestCallbackPtr,
    Cronet_UrlRequestPtr,
    Cronet_UrlResponseInfoPtr,
    Cronet_ErrorPtr,
);
pub type OnCanceledFunc = unsafe extern "C" fn(
    Cronet_UrlRequestCallbackPtr,
    Cronet_UrlRequestPtr,
    Cronet_UrlResponseInfoPtr,
);

extern "C" {
    pub fn Cronet_EngineParams_Create() -> Cronet_EngineParamsPtr;
    pub fn Cronet_EngineParams_Destroy(params: Cronet_EngineParamsPtr);
    pub fn Cronet_EngineParams_enable_http2_set(params: Cronet_EngineParamsPtr, v: bool);
    pub fn Cronet_EngineParams_enable_quic_set(params: Cronet_EngineParamsPtr, v: bool);
    pub fn Cronet_EngineParams_enable_brotli_set(params: Cronet_EngineParamsPtr, v: bool);
    pub fn Cronet_EngineParams_user_agent_set(params: Cronet_EngineParamsPtr, ua: Cronet_String);
    pub fn Cronet_EngineParams_storage_path_set(params: Cronet_EngineParamsPtr, p: Cronet_String);
    pub fn Cronet_EngineParams_http_cache_mode_set(params: Cronet_EngineParamsPtr, mode: c_int);
    pub fn Cronet_EngineParams_http_cache_max_size_set(params: Cronet_EngineParamsPtr, size: i64);
    pub fn Cronet_EngineParams_enable_check_result_set(params: Cronet_EngineParamsPtr, v: bool);
    pub fn Cronet_EngineParams_experimental_options_set(
        params: Cronet_EngineParamsPtr,
        opts: Cronet_String,
    );

    pub fn Cronet_Engine_Create() -> Cronet_EnginePtr;
    pub fn Cronet_Engine_Destroy(engine: Cronet_EnginePtr);
    pub fn Cronet_Engine_Shutdown(engine: Cronet_EnginePtr) -> c_int;
    pub fn Cronet_Engine_StartWithParams(
        engine: Cronet_EnginePtr,
        params: Cronet_EngineParamsPtr,
    ) -> c_int;

    pub fn Cronet_Executor_CreateWith(func: ExecuteFunc) -> Cronet_ExecutorPtr;
    pub fn Cronet_Executor_Destroy(executor: Cronet_ExecutorPtr);
    pub fn Cronet_Executor_SetClientContext(
        executor: Cronet_ExecutorPtr,
        ctx: Cronet_ClientContext,
    );
    pub fn Cronet_Executor_GetClientContext(executor: Cronet_ExecutorPtr) -> Cronet_ClientContext;

    pub fn Cronet_Runnable_Run(runnable: Cronet_RunnablePtr);
    pub fn Cronet_Runnable_Destroy(runnable: Cronet_RunnablePtr);

    pub fn Cronet_Buffer_Create() -> Cronet_BufferPtr;
    pub fn Cronet_Buffer_Destroy(buffer: Cronet_BufferPtr);
    pub fn Cronet_Buffer_InitWithAlloc(buffer: Cronet_BufferPtr, size: u64);
    pub fn Cronet_Buffer_GetData(buffer: Cronet_BufferPtr) -> *mut c_void;

    pub fn Cronet_HttpHeader_Create() -> Cronet_HttpHeaderPtr;
    pub fn Cronet_HttpHeader_Destroy(header: Cronet_HttpHeaderPtr);
    pub fn Cronet_HttpHeader_name_set(header: Cronet_HttpHeaderPtr, name: Cronet_String);
    pub fn Cronet_HttpHeader_value_set(header: Cronet_HttpHeaderPtr, value: Cronet_String);
    pub fn Cronet_HttpHeader_name_get(header: Cronet_HttpHeaderPtr) -> Cronet_String;
    pub fn Cronet_HttpHeader_value_get(header: Cronet_HttpHeaderPtr) -> Cronet_String;

    pub fn Cronet_UrlRequestParams_Create() -> Cronet_UrlRequestParamsPtr;
    pub fn Cronet_UrlRequestParams_Destroy(params: Cronet_UrlRequestParamsPtr);
    pub fn Cronet_UrlRequestParams_http_method_set(
        params: Cronet_UrlRequestParamsPtr,
        method: Cronet_String,
    );
    pub fn Cronet_UrlRequestParams_request_headers_add(
        params: Cronet_UrlRequestParamsPtr,
        header: Cronet_HttpHeaderPtr,
    );

    pub fn Cronet_UrlRequestCallback_CreateWith(
        on_redirect: OnRedirectReceivedFunc,
        on_response_started: OnResponseStartedFunc,
        on_read_completed: OnReadCompletedFunc,
        on_succeeded: OnSucceededFunc,
        on_failed: OnFailedFunc,
        on_canceled: OnCanceledFunc,
    ) -> Cronet_UrlRequestCallbackPtr;
    pub fn Cronet_UrlRequestCallback_Destroy(cb: Cronet_UrlRequestCallbackPtr);
    pub fn Cronet_UrlRequestCallback_SetClientContext(
        cb: Cronet_UrlRequestCallbackPtr,
        ctx: Cronet_ClientContext,
    );
    pub fn Cronet_UrlRequestCallback_GetClientContext(
        cb: Cronet_UrlRequestCallbackPtr,
    ) -> Cronet_ClientContext;

    pub fn Cronet_UrlRequest_Create() -> Cronet_UrlRequestPtr;
    pub fn Cronet_UrlRequest_Destroy(request: Cronet_UrlRequestPtr);
    pub fn Cronet_UrlRequest_InitWithParams(
        request: Cronet_UrlRequestPtr,
        engine: Cronet_EnginePtr,
        url: Cronet_String,
        params: Cronet_UrlRequestParamsPtr,
        callback: Cronet_UrlRequestCallbackPtr,
        executor: Cronet_ExecutorPtr,
    ) -> c_int;
    pub fn Cronet_UrlRequest_Start(request: Cronet_UrlRequestPtr) -> c_int;
    pub fn Cronet_UrlRequest_Read(request: Cronet_UrlRequestPtr, buffer: Cronet_BufferPtr)
        -> c_int;
    pub fn Cronet_UrlRequest_FollowRedirect(request: Cronet_UrlRequestPtr) -> c_int;
    pub fn Cronet_UrlRequest_Cancel(request: Cronet_UrlRequestPtr);

    pub fn Cronet_UrlResponseInfo_url_get(info: Cronet_UrlResponseInfoPtr) -> Cronet_String;
    pub fn Cronet_UrlResponseInfo_http_status_code_get(info: Cronet_UrlResponseInfoPtr) -> i32;
    pub fn Cronet_UrlResponseInfo_all_headers_list_size(info: Cronet_UrlResponseInfoPtr) -> u32;
    pub fn Cronet_UrlResponseInfo_all_headers_list_at(
        info: Cronet_UrlResponseInfoPtr,
        index: u32,
    ) -> Cronet_HttpHeaderPtr;

    pub fn Cronet_Error_error_code_get(error: Cronet_ErrorPtr) -> c_int;
    pub fn Cronet_Error_message_get(error: Cronet_ErrorPtr) -> Cronet_String;
    pub fn Cronet_Error_internal_error_code_get(error: Cronet_ErrorPtr) -> i32;
    pub fn Cronet_Error_immediately_retryable_get(error: Cronet_ErrorPtr) -> bool;
    pub fn Cronet_Error_quic_detailed_error_code_get(error: Cronet_ErrorPtr) -> i32;
}

// Test-only custom backing storage lets a loopback request observe the actual
// Cronet buffer destructor, including when the native network thread owns it.
#[cfg(test)]
pub type Cronet_BufferCallbackPtr = *mut c_void;

#[cfg(test)]
extern "C" {
    pub fn Cronet_BufferCallback_CreateWith(
        on_destroy: unsafe extern "C" fn(Cronet_BufferCallbackPtr, Cronet_BufferPtr),
    ) -> Cronet_BufferCallbackPtr;
    pub fn Cronet_BufferCallback_Destroy(cb: Cronet_BufferCallbackPtr);
    pub fn Cronet_BufferCallback_SetClientContext(
        cb: Cronet_BufferCallbackPtr,
        ctx: Cronet_ClientContext,
    );
    pub fn Cronet_BufferCallback_GetClientContext(
        cb: Cronet_BufferCallbackPtr,
    ) -> Cronet_ClientContext;
    pub fn Cronet_Buffer_InitWithDataAndCallback(
        buffer: Cronet_BufferPtr,
        data: *mut c_void,
        size: u64,
        cb: Cronet_BufferCallbackPtr,
    );
}
