mod admission;
mod lifecycle;
pub mod protocol;

pub mod client;
pub mod processes;
pub mod server;

pub use client::{
    daemon_cef_render, daemon_cef_render_with_executable, daemon_http_get,
    daemon_http_get_with_executable, daemon_ping, daemon_stop, is_daemon_running,
    record_startup_executable_identity, resolve_daemon_executable, DaemonClient, DaemonTarget,
};
pub(crate) use client::{
    daemon_search_http, prepare_override_executable, replacement_executable,
    resolve_invocation_binary_path, DaemonSearchRequest, ReplacementExecutable,
};
pub(crate) use lifecycle::try_acquire_daemon_lock;
pub use protocol::{
    lock_path, log_path, socket_path, storage_key, DaemonRequest, DaemonResponseHeader,
    DaemonStatus, BUILD_ID, LOCK_NAME, LOG_NAME, MAX_FRAME_BODY_BYTES, MAX_HEADER_LINE_BYTES,
    PROTOCOL_VERSION, SOCKET_NAME,
};
pub use server::run_daemon;

#[derive(Default, serde::Serialize)]
pub struct DaemonStatusJson {
    pub supported: bool,
    pub running: bool,
    pub pid: Option<u32>,
    pub protocol_version: Option<u32>,
    pub build_id: Option<String>,
    pub active_requests: usize,
    pub cronet_slots: usize,
    pub cef_renderers_alive: usize,
}

pub async fn daemon_status_json(state_dir: &std::path::Path) -> DaemonStatusJson {
    match daemon_ping(state_dir).await {
        Some(st) => DaemonStatusJson {
            supported: true,
            running: true,
            pid: Some(st.pid),
            protocol_version: Some(st.protocol_version),
            build_id: Some(st.build_id),
            active_requests: st.active_requests,
            cronet_slots: st.cronet_slots,
            cef_renderers_alive: st.cef_renderers_alive,
        },
        None => DaemonStatusJson {
            supported: true,
            ..Default::default()
        },
    }
}
