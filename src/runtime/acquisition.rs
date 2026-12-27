//! The two acquisition modes share network operations. Only an anonymous
//! runtime can be passed to persistent services or public routing.
use super::{
    AuthenticatedSession, CdpRenderer, PinnedCookieJar, ProxyPolicy, RobotsCache, RuntimeConfig,
    RuntimeContext, TransportClient, WebBotAuthSigner,
};
use crate::politeness::OriginPoliteness;
use crate::surface::CallerSurface;
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Ephemeral and pinned. In particular there is no state directory, daemon,
/// CEF, signer, provider client, or disk cache in this type.
pub struct AuthenticatedContext {
    session: AuthenticatedSession,
    timeout: Duration,
    proxy: ProxyPolicy,
    max_response_bytes: Option<usize>,
    pdf_worker_executable: Option<PathBuf>,
    caller_surface: CallerSurface,
    cdp_timeout: Duration,
    cdp: Option<Arc<CdpRenderer>>,
    robots: RobotsCache,
    politeness: OriginPoliteness,
    client: Mutex<Option<Arc<TransportClient>>>,
    http1: Mutex<Option<Arc<TransportClient>>>,
    robots_client: Mutex<Option<Arc<TransportClient>>>,
}

impl AuthenticatedContext {
    pub fn new(config: RuntimeConfig, jar: PinnedCookieJar, output_dir: Option<PathBuf>) -> Self {
        let politeness = OriginPoliteness::new();
        let cdp = if config.proxy.is_active() {
            None
        } else {
            config.resolve_cdp_url().map(|endpoint| {
                Arc::new(CdpRenderer::env_only(endpoint).with_politeness(&politeness))
            })
        };
        Self {
            session: AuthenticatedSession::new(jar, output_dir),
            timeout: config.timeout,
            proxy: config.proxy,
            max_response_bytes: config.max_response_bytes,
            pdf_worker_executable: config.pdf_worker_executable,
            caller_surface: config.caller_surface,
            cdp_timeout: config.cdp_timeout,
            cdp,
            robots: RobotsCache::with_politeness(&politeness),
            politeness,
            client: Mutex::default(),
            http1: Mutex::default(),
            robots_client: Mutex::default(),
        }
    }

    fn ephemeral(
        &self,
        slot: &Mutex<Option<Arc<TransportClient>>>,
        http1: bool,
    ) -> Result<Arc<TransportClient>> {
        let mut value = slot
            .lock()
            .map_err(|_| anyhow::anyhow!("ephemeral client lock poisoned"))?;
        if let Some(client) = value.as_ref() {
            return Ok(Arc::clone(client));
        }
        let client = if http1 {
            TransportClient::new_ephemeral_http1_with_policy(self.proxy.clone(), self.timeout)?
        } else {
            TransportClient::new_ephemeral_direct_with_policy(self.proxy.clone(), self.timeout)?
        };
        let client = Arc::new(client.with_politeness(&self.politeness));
        *value = Some(Arc::clone(&client));
        Ok(client)
    }
}

mod sealed {
    use super::*;

    #[derive(Clone, Copy)]
    pub enum Access<'a> {
        Anonymous(&'a RuntimeContext),
        Public(&'a RuntimeContext),
        Authenticated(&'a AuthenticatedContext),
    }

    pub trait Sealed {
        fn access(&self) -> Access<'_>;
    }
    impl Sealed for Access<'_> {
        fn access(&self) -> Access<'_> {
            *self
        }
    }
    impl Sealed for RuntimeContext {
        fn access(&self) -> Access<'_> {
            Access::Anonymous(self)
        }
    }
    impl Sealed for AuthenticatedContext {
        fn access(&self) -> Access<'_> {
            Access::Authenticated(self)
        }
    }
    impl<T: Sealed + ?Sized> Sealed for Arc<T> {
        fn access(&self) -> Access<'_> {
            self.as_ref().access()
        }
    }
}
use sealed::Access;

/// Sealed dispatch over the two contexts accepted by ordinary fetch and crawl.
pub trait Acquisition: sealed::Sealed + Send + Sync {
    fn anonymous(&self) -> Option<&RuntimeContext> {
        match self.access() {
            Access::Anonymous(runtime) | Access::Public(runtime) => Some(runtime),
            Access::Authenticated(_) => None,
        }
    }

    fn is_authenticated(&self) -> bool {
        matches!(self.access(), Access::Authenticated(_))
    }
}
impl<T: sealed::Sealed + Send + Sync + ?Sized> Acquisition for T {}

impl dyn Acquisition + '_ {
    /// Carry the route through the entire acquisition tree. A caller which
    /// forgets the policy on a derived fetch must not even replay unverified
    /// cache entries. The concrete access type remains private to this module.
    pub(crate) fn scope(&self, public_only: bool) -> Result<impl Acquisition + '_> {
        match (self.access(), public_only) {
            (Access::Public(_), false) => anyhow::bail!("cannot downgrade public-only routing"),
            (access, false) => Ok(access),
            (Access::Authenticated(_), true) => {
                anyhow::bail!("public-only routing cannot use authentication")
            }
            (Access::Anonymous(ctx) | Access::Public(ctx), true) => {
                anyhow::ensure!(
                    !ctx.config.proxy.is_active(),
                    "public-only routing cannot use a proxy"
                );
                Ok(Access::Public(ctx))
            }
        }
    }

    pub(crate) fn auth_session(&self) -> Option<&AuthenticatedSession> {
        match self.access() {
            Access::Anonymous(_) | Access::Public(_) => None,
            Access::Authenticated(ctx) => Some(&ctx.session),
        }
    }

    pub(crate) fn client(&self) -> Result<Arc<TransportClient>> {
        match self.access() {
            Access::Public(ctx) => Ok(Arc::new(TransportClient::public_only(
                ctx.config.timeout,
                &ctx.politeness,
            ))),
            Access::Anonymous(ctx) => ctx.client(),
            Access::Authenticated(ctx) => ctx.ephemeral(&ctx.client, false),
        }
    }

    pub(crate) fn http1_fallback_client(&self) -> Result<Arc<TransportClient>> {
        match self.access() {
            Access::Public(_) => self.client(),
            Access::Anonymous(ctx) => ctx.http1_fallback_client(),
            Access::Authenticated(ctx) => ctx.ephemeral(&ctx.http1, true),
        }
    }

    pub(crate) fn robots_client(&self) -> Result<Arc<TransportClient>> {
        match self.access() {
            Access::Anonymous(_) | Access::Public(_) => self.client(),
            Access::Authenticated(ctx) => ctx.ephemeral(&ctx.robots_client, true),
        }
    }

    pub(crate) fn robots(&self) -> &RobotsCache {
        match self.access() {
            Access::Anonymous(ctx) | Access::Public(ctx) => &ctx.robots,
            Access::Authenticated(ctx) => &ctx.robots,
        }
    }

    pub(crate) fn cdp_renderer(&self) -> Option<Arc<CdpRenderer>> {
        match self.access() {
            Access::Public(_) => None,
            Access::Anonymous(ctx) => ctx.cdp_renderer(),
            Access::Authenticated(ctx) => ctx.cdp.clone(),
        }
    }

    pub(crate) fn cef_usable(&self) -> bool {
        matches!(self.access(), Access::Anonymous(ctx) if ctx.cef_usable())
    }

    pub(crate) async fn resolve_web_bot_auth_signer_for_url(
        &self,
        url: &url::Url,
    ) -> Result<Option<Arc<WebBotAuthSigner>>> {
        match self.anonymous() {
            Some(ctx) => ctx.resolve_web_bot_auth_signer_for_url(url).await,
            None => Ok(None),
        }
    }

    pub(crate) fn timeout(&self) -> Duration {
        match self.access() {
            Access::Anonymous(ctx) | Access::Public(ctx) => ctx.config.timeout,
            Access::Authenticated(ctx) => ctx.timeout,
        }
    }

    pub(crate) fn cdp_timeout(&self) -> Duration {
        match self.access() {
            Access::Anonymous(ctx) | Access::Public(ctx) => ctx.config.cdp_timeout,
            Access::Authenticated(ctx) => ctx.cdp_timeout,
        }
    }

    pub(crate) fn proxy(&self) -> &ProxyPolicy {
        match self.access() {
            Access::Anonymous(ctx) | Access::Public(ctx) => &ctx.config.proxy,
            Access::Authenticated(ctx) => &ctx.proxy,
        }
    }

    pub(crate) fn max_response_bytes(&self) -> Option<usize> {
        match self.access() {
            Access::Anonymous(ctx) | Access::Public(ctx) => ctx.config.max_response_bytes,
            Access::Authenticated(ctx) => ctx.max_response_bytes,
        }
    }

    pub(crate) fn pdf_worker(&self) -> Option<&Path> {
        match self.access() {
            Access::Anonymous(ctx) | Access::Public(ctx) => {
                ctx.config.pdf_worker_executable.as_deref()
            }
            Access::Authenticated(ctx) => ctx.pdf_worker_executable.as_deref(),
        }
    }

    pub(crate) fn caller_surface(&self) -> CallerSurface {
        match self.access() {
            Access::Anonymous(ctx) | Access::Public(ctx) => ctx.config.caller_surface,
            Access::Authenticated(ctx) => ctx.caller_surface,
        }
    }

    pub(crate) async fn capture_history_ticket_async(&self) -> crate::history::HistoryTicket {
        match self.anonymous() {
            Some(ctx) => ctx.capture_history_ticket_async().await,
            None => crate::history::HistoryTicket::DISABLED,
        }
    }

    pub(crate) async fn record_history_with_ticket_async<F, R>(
        &self,
        ticket: crate::history::HistoryTicket,
        f: F,
    ) -> Option<R>
    where
        F: FnOnce(crate::history::HistoryRecorder) -> Option<R> + Send + 'static,
        R: Send + 'static,
    {
        self.anonymous()?
            .record_history_with_ticket_async(ticket, f)
            .await
    }
}
