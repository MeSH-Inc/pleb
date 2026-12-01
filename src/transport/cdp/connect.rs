use anyhow::Result;
use std::net::IpAddr;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{client_async_tls_with_config, Connector, MaybeTlsStream, WebSocketStream};
use url::Url;

use super::{
    cdp_err, is_ip_self_ssrf, is_loopback_ip, map_connect_io_or_transport,
    map_ws_or_transport_error, resolve_cdp_access_headers, resolve_cdp_access_headers_env_only,
    run_before, CdpRenderer, MAX_HTML_BYTES,
};
use crate::transport::TransportErrorKind;

impl CdpRenderer {
    fn rustls_client_config(&self) -> Result<Arc<rustls::ClientConfig>> {
        crate::transport::shared_cdp_tls_config()
            .map_err(|e| cdp_err(TransportErrorKind::Network, e.to_string()))
    }

    pub(super) async fn connect_cdp_ws(
        &self,
        ws_url: &Url,
        target_url: Option<&Url>,
        display_target: &str,
        deadline: Instant,
    ) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, IpAddr, u16)> {
        let access_headers = if ws_url.scheme() == "wss" {
            if self.env_only_access_creds {
                resolve_cdp_access_headers_env_only(ws_url)?
            } else {
                resolve_cdp_access_headers(&self.state_dir, ws_url)?
            }
        } else {
            None
        };

        let host = ws_url
            .host_str()
            .ok_or_else(|| cdp_err(TransportErrorKind::Network, "CDP URL must include a host"))?;
        let port = ws_url.port_or_known_default().ok_or_else(|| {
            cdp_err(
                TransportErrorKind::Network,
                "CDP URL must include a valid port",
            )
        })?;
        let connect_addr = format!("{host}:{port}");

        let tcp_stream = run_before(
            deadline,
            TcpStream::connect(&connect_addr),
            "CDP TCP connect",
            display_target,
        )
        .await
        .map_err(|e| map_connect_io_or_transport(e, display_target))?;

        let peer_ip = tcp_stream
            .peer_addr()
            .map_err(|e| {
                cdp_err(
                    TransportErrorKind::Network,
                    format!("failed to inspect CDP socket peer address: {e}"),
                )
            })?
            .ip();

        if ws_url.scheme() == "ws" && !is_loopback_ip(peer_ip) {
            return Err(cdp_err(
                TransportErrorKind::RedirectBlocked,
                "plaintext ws:// CDP connection resolved to non-loopback IP address",
            ));
        }

        if let Some(target) = target_url {
            if is_ip_self_ssrf(target, peer_ip, port) {
                return Err(cdp_err(
                    TransportErrorKind::RedirectBlocked,
                    "target URL resolves to the configured CDP endpoint (self-SSRF blocked)",
                ));
            }
        }

        let mut request = ws_url.as_str().into_client_request().map_err(|_| {
            cdp_err(
                TransportErrorKind::Network,
                "invalid CDP WebSocket upgrade request",
            )
        })?;
        if let Some((client_id, client_secret)) = access_headers {
            let id_val = HeaderValue::from_str(&client_id).map_err(|_| {
                cdp_err(
                    TransportErrorKind::Network,
                    "invalid CF-Access-Client-Id header value",
                )
            })?;
            let secret_val = HeaderValue::from_str(&client_secret).map_err(|_| {
                cdp_err(
                    TransportErrorKind::Network,
                    "invalid CF-Access-Client-Secret header value",
                )
            })?;
            request.headers_mut().insert("CF-Access-Client-Id", id_val);
            request
                .headers_mut()
                .insert("CF-Access-Client-Secret", secret_val);
        }

        let mut ws_config = WebSocketConfig::default();
        ws_config.max_message_size = Some(MAX_HTML_BYTES);
        ws_config.max_frame_size = Some(MAX_HTML_BYTES);

        let connector = if ws_url.scheme() == "wss" {
            Connector::Rustls(self.rustls_client_config()?)
        } else {
            Connector::Plain
        };

        let (ws_stream, _) = run_before(
            deadline,
            client_async_tls_with_config(request, tcp_stream, Some(ws_config), Some(connector)),
            "CDP WebSocket handshake",
            display_target,
        )
        .await
        .map_err(|e| map_ws_or_transport_error(e, display_target))?;

        Ok((ws_stream, peer_ip, port))
    }
}
