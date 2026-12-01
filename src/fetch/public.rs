use std::sync::Arc;

use thiserror::Error;

use super::{
    fetch_batch_requests, fetch_document, BatchItemResult, BatchRequest, FetchError, FetchOptions,
    FetchOutput,
};
use crate::context::RuntimeContext;
use crate::extract::OutputFormat;
use crate::policy::{is_local_or_private_host, RenderMode, ResourcePolicy};
use crate::transport::reveal::RevealPolicy;

#[derive(Debug, Error)]
pub enum PublicRequestError {
    #[error("public requests cannot use an authenticated --storage-state runtime")]
    AuthenticatedRuntime,
    #[error("public requests cannot run when an explicit proxy is configured")]
    ExplicitProxy,
    #[error("invalid '{parameter}': {source}")]
    InvalidUrl {
        parameter: String,
        source: FetchError,
    },
    #[error("'{parameter}' must not contain userinfo credentials")]
    Userinfo { parameter: String },
    #[error(
        "'{parameter}' targets a local or private host, which is disallowed for public requests"
    )]
    PrivateHost { parameter: String },
    #[error(transparent)]
    InvalidOptions(#[from] FetchError),
    #[error("public requests forbid format='raw' and format='axtree'")]
    OutputFormat,
    #[error("public requests require render='auto' or 'cronet'")]
    RenderMode,
    #[error(
        "public requests forbid browser actions ('reveal', 'scroll', and 'wait_for_selector')"
    )]
    BrowserAction,
    #[error("public requests permit only resources='none' or 'manifest'")]
    ResourcePolicy,
    #[error("public requests forbid 'stage_resources'")]
    ResourceStaging,
    #[error("public request was validated with a different local-host policy")]
    RuntimePolicyMismatch,
}

pub(crate) fn public_egress(ctx: &RuntimeContext) -> Result<bool, PublicRequestError> {
    if ctx.is_authenticated() {
        return Err(PublicRequestError::AuthenticatedRuntime);
    }
    if ctx.config.proxy.is_some() {
        return Err(PublicRequestError::ExplicitProxy);
    }
    Ok(!ctx.config.allow_local_mcp_batch_for_tests)
}

pub(crate) fn validate_public_runtime(
    ctx: &RuntimeContext,
    public_only: bool,
) -> Result<(), PublicRequestError> {
    if public_egress(ctx)? != public_only {
        return Err(PublicRequestError::RuntimePolicyMismatch);
    }
    Ok(())
}

pub(crate) fn validate_public_format(format: OutputFormat) -> Result<(), PublicRequestError> {
    if matches!(format, OutputFormat::Raw | OutputFormat::Axtree) {
        return Err(PublicRequestError::OutputFormat);
    }
    Ok(())
}

#[derive(Debug)]
pub struct PublicUrl(String);

impl PublicUrl {
    pub fn parse(
        ctx: &RuntimeContext,
        raw: &str,
        parameter: &str,
    ) -> Result<Self, PublicRequestError> {
        let parsed =
            super::parse_http_url(raw).map_err(|source| PublicRequestError::InvalidUrl {
                parameter: parameter.to_owned(),
                source,
            })?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(PublicRequestError::Userinfo {
                parameter: parameter.to_owned(),
            });
        }
        if !ctx.config.allow_local_mcp_batch_for_tests
            && is_local_or_private_host(parsed.host_str().unwrap_or(""))
        {
            return Err(PublicRequestError::PrivateHost {
                parameter: parameter.to_owned(),
            });
        }
        Ok(Self(parsed.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

#[derive(Debug)]
pub struct PublicFetchRequest {
    url: PublicUrl,
    options: FetchOptions,
    metadata_only: bool,
}

impl PublicFetchRequest {
    pub fn new(
        ctx: &RuntimeContext,
        raw_url: &str,
        options: FetchOptions,
        metadata_only: bool,
    ) -> Result<Self, PublicRequestError> {
        Self::with_url_parameter(ctx, raw_url, "url", options, metadata_only)
    }

    pub(crate) fn with_url_parameter(
        ctx: &RuntimeContext,
        raw_url: &str,
        parameter: &str,
        mut options: FetchOptions,
        metadata_only: bool,
    ) -> Result<Self, PublicRequestError> {
        let public_only = public_egress(ctx)?;
        let url = PublicUrl::parse(ctx, raw_url, parameter)?;
        super::validate_fetch_options(&options)?;
        validate_public_format(options.extract.format)?;
        if matches!(options.render, RenderMode::Cef | RenderMode::Cdp) {
            return Err(PublicRequestError::RenderMode);
        }
        if options.reveal != RevealPolicy::None
            || options.scroll_steps > 0
            || options.wait_for_selector.is_some()
        {
            return Err(PublicRequestError::BrowserAction);
        }
        if !matches!(
            options.resources,
            ResourcePolicy::None | ResourcePolicy::Manifest
        ) {
            return Err(PublicRequestError::ResourcePolicy);
        }
        if !options.stage_resources.is_empty() {
            return Err(PublicRequestError::ResourceStaging);
        }
        options.render = RenderMode::Cronet;
        options.public_only = public_only;
        Ok(Self {
            url,
            options,
            metadata_only,
        })
    }

    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    pub fn options(&self) -> &FetchOptions {
        &self.options
    }

    pub fn metadata_only(&self) -> bool {
        self.metadata_only
    }

    pub fn max_bytes(&self) -> Option<usize> {
        self.options.extract.max_bytes
    }

    pub(crate) fn into_batch_request(self) -> BatchRequest {
        BatchRequest {
            url: self.url.into_string(),
            fetch: self.options,
            metadata_only: self.metadata_only,
        }
    }
}

impl From<PublicRequestError> for FetchError {
    fn from(error: PublicRequestError) -> Self {
        Self::InvalidInput(error.to_string())
    }
}

pub async fn fetch_public_document(
    ctx: &RuntimeContext,
    request: &PublicFetchRequest,
) -> Result<FetchOutput, FetchError> {
    validate_public_runtime(ctx, request.options().public_only)?;
    fetch_document(ctx, request.url(), request.options()).await
}

pub async fn fetch_public_batch<F>(
    ctx: Arc<RuntimeContext>,
    requests: Vec<PublicFetchRequest>,
    concurrency: usize,
    mut on_complete: F,
) -> Vec<(usize, BatchItemResult)>
where
    F: FnMut(usize, &BatchItemResult),
{
    if let Some(error) = requests
        .iter()
        .find_map(|request| validate_public_runtime(&ctx, request.options().public_only).err())
    {
        let message = error.to_string();
        return requests
            .into_iter()
            .enumerate()
            .map(|(index, request)| {
                let item = BatchItemResult::from_result(
                    request.url(),
                    Err(FetchError::InvalidInput(message.clone())),
                    request.metadata_only(),
                );
                on_complete(index, &item);
                (index, item)
            })
            .collect();
    }
    fetch_batch_requests(
        ctx,
        requests
            .into_iter()
            .map(PublicFetchRequest::into_batch_request),
        concurrency,
        on_complete,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::storage_state::{CookieDomainPin, PinnedCookieJar};
    use crate::context::{ensure_private_dir, RuntimeConfig};
    use crate::crawl::{self, CrawlOptions, MapOptions, PublicCrawlRequest, PublicMapRequest};
    use crate::extract::ExtractOptions;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PUBLIC_URL: &str = "https://example.com/guide";
    const LOCAL_URL: &str = "http://127.0.0.1/guide";
    const USERINFO_URL: &str = "https://:secret@example.com/guide";

    struct StateDirectory(PathBuf);

    impl StateDirectory {
        fn new() -> Self {
            static SEQUENCE: AtomicUsize = AtomicUsize::new(1000);
            std::env::set_var("PLEB_NO_HOME_CEF", "1");
            std::env::set_var("PLEB_NO_KEYCHAIN", "1");
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/pleb-t-{}-{sequence}", std::process::id()));
            ensure_private_dir(&path).unwrap();
            Self(path)
        }

        fn config(&self) -> RuntimeConfig {
            RuntimeConfig {
                state_dir: self.0.clone(),
                no_web_bot_auth: true,
                ..Default::default()
            }
        }
    }

    impl Drop for StateDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn public_url_checks_scheme_userinfo_and_host() {
        let directory = StateDirectory::new();
        let ctx = RuntimeContext::new(directory.config()).unwrap();
        assert!(matches!(
            PublicUrl::parse(&ctx, "file:///guide", "urls[0]"),
            Err(PublicRequestError::InvalidUrl { parameter, .. }) if parameter == "urls[0]"
        ));
        for url in ["https://user@example.com", USERINFO_URL] {
            assert!(matches!(
                PublicUrl::parse(&ctx, url, "url"),
                Err(PublicRequestError::Userinfo { .. })
            ));
        }
        for host in [
            "127.0.0.1",
            "localhost",
            "169.254.169.254",
            "[::1]",
            "10.0.0.1",
            "printer.local",
        ] {
            assert!(
                matches!(
                    PublicUrl::parse(&ctx, &format!("http://{host}"), "url"),
                    Err(PublicRequestError::PrivateHost { .. })
                ),
                "{host}"
            );
        }
        let url = PublicUrl::parse(&ctx, PUBLIC_URL, "url").unwrap();
        assert_eq!(url.as_str(), PUBLIC_URL);
        assert_eq!(url.into_string(), PUBLIC_URL);
    }

    #[test]
    fn public_requests_reject_authenticated_and_proxy_runtimes() {
        let directory = StateDirectory::new();
        let proxy = RuntimeContext::new(RuntimeConfig {
            proxy: Some("http://proxy.example.com:8080".to_owned()),
            ..directory.config()
        })
        .unwrap();
        let pin = CookieDomainPin::parse("example.com").unwrap();
        let jar = PinnedCookieJar::from_json_bytes(
            br#"{"cookies":[{"name":"session","value":"test","domain":"example.com","path":"/","expires":-1,"httpOnly":true,"secure":true,"sameSite":"Lax"}]}"#,
            pin,
        ).unwrap();
        let authenticated =
            RuntimeContext::new_authenticated(directory.config(), jar, None).unwrap();

        for (ctx, expected) in [
            (proxy, PublicRequestError::ExplicitProxy),
            (authenticated, PublicRequestError::AuthenticatedRuntime),
        ] {
            for error in [
                PublicFetchRequest::new(&ctx, PUBLIC_URL, FetchOptions::default(), false)
                    .unwrap_err(),
                PublicCrawlRequest::new(&ctx, PUBLIC_URL, CrawlOptions::default()).unwrap_err(),
                PublicMapRequest::new(&ctx, PUBLIC_URL, MapOptions::default()).unwrap_err(),
            ] {
                assert_eq!(
                    std::mem::discriminant(&error),
                    std::mem::discriminant(&expected),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn public_fetch_rejects_disallowed_options() {
        let directory = StateDirectory::new();
        let ctx = RuntimeContext::new(directory.config()).unwrap();
        let reject = |options, expected| {
            let error = PublicFetchRequest::new(&ctx, PUBLIC_URL, options, false).unwrap_err();
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected),
                "{error}"
            );
        };

        for render in [RenderMode::Cef, RenderMode::Cdp] {
            reject(
                FetchOptions {
                    render,
                    ..Default::default()
                },
                PublicRequestError::RenderMode,
            );
        }
        for format in [OutputFormat::Raw, OutputFormat::Axtree] {
            reject(
                FetchOptions {
                    extract: ExtractOptions {
                        format,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                PublicRequestError::OutputFormat,
            );
        }
        for options in [
            FetchOptions {
                reveal: RevealPolicy::Tabs,
                ..Default::default()
            },
            FetchOptions {
                scroll_steps: 1,
                ..Default::default()
            },
            FetchOptions {
                scroll_steps: usize::MAX,
                ..Default::default()
            },
            FetchOptions {
                wait_for_selector: Some("main".to_owned()),
                ..Default::default()
            },
        ] {
            reject(options, PublicRequestError::BrowserAction);
        }
        for resources in [
            ResourcePolicy::Diagrams,
            ResourcePolicy::Transcripts,
            ResourcePolicy::All,
        ] {
            reject(
                FetchOptions {
                    resources,
                    ..Default::default()
                },
                PublicRequestError::ResourcePolicy,
            );
        }
        reject(
            FetchOptions {
                stage_resources: vec!["r_12345678".to_owned()],
                ..Default::default()
            },
            PublicRequestError::ResourceStaging,
        );
        for options in [
            FetchOptions {
                extract: ExtractOptions {
                    outline: true,
                    focus: Some("guide".to_owned()),
                    ..Default::default()
                },
                ..Default::default()
            },
            FetchOptions {
                expected_sha256: Some("invalid".to_owned()),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                PublicFetchRequest::new(&ctx, PUBLIC_URL, options, false),
                Err(PublicRequestError::InvalidOptions(
                    FetchError::InvalidInput(_)
                ))
            ));
        }
    }

    #[test]
    fn public_fetch_pins_renderer_and_egress() {
        let directory = StateDirectory::new();
        let ctx = RuntimeContext::new(directory.config()).unwrap();
        let request = PublicFetchRequest::new(
            &ctx,
            PUBLIC_URL,
            FetchOptions {
                render: RenderMode::Auto,
                public_only: false,
                resources: ResourcePolicy::Manifest,
                extract: ExtractOptions {
                    max_bytes: Some(123),
                    ..Default::default()
                },
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert_eq!(request.url(), PUBLIC_URL);
        assert_eq!(request.options().render, RenderMode::Cronet);
        assert!(request.options().public_only);
        assert!(request.metadata_only());
        assert_eq!(request.max_bytes(), Some(123));

        let request = request.into_batch_request();
        assert_eq!(request.url, PUBLIC_URL);
        assert_eq!(request.fetch.render, RenderMode::Cronet);
        assert!(request.fetch.public_only);
        assert!(request.metadata_only);
    }

    #[test]
    fn public_traversal_checks_seed_and_pins_egress() {
        let directory = StateDirectory::new();
        let ctx = RuntimeContext::new(directory.config()).unwrap();
        let crawl = |url| PublicCrawlRequest::new(&ctx, url, CrawlOptions::default());
        let map = |url| PublicMapRequest::new(&ctx, url, MapOptions::default());
        for (url, expected) in [
            ("file:///guide", "only http and https"),
            (USERINFO_URL, "userinfo credentials"),
            (LOCAL_URL, "local or private host"),
        ] {
            for error in [crawl(url).unwrap_err(), map(url).unwrap_err()] {
                assert!(error.to_string().contains(expected), "{error}");
            }
        }
        assert!(crawl(PUBLIC_URL).unwrap().options().public_only);
        assert!(map(PUBLIC_URL).unwrap().options().public_only);
        for format in [OutputFormat::Raw, OutputFormat::Axtree] {
            assert!(matches!(
                PublicCrawlRequest::new(
                    &ctx,
                    PUBLIC_URL,
                    CrawlOptions {
                        format,
                        ..Default::default()
                    }
                ),
                Err(PublicRequestError::OutputFormat)
            ));
        }
    }

    #[tokio::test]
    async fn public_execution_rejects_requests_validated_with_different_egress() {
        let directory = StateDirectory::new();
        let mut ctx = RuntimeContext::new(RuntimeConfig {
            allow_local_mcp_batch_for_tests: true,
            ..directory.config()
        })
        .unwrap();
        let fetch =
            PublicFetchRequest::new(&ctx, LOCAL_URL, FetchOptions::default(), false).unwrap();
        let crawl = PublicCrawlRequest::new(&ctx, LOCAL_URL, CrawlOptions::default()).unwrap();
        let map = PublicMapRequest::new(&ctx, LOCAL_URL, MapOptions::default()).unwrap();
        assert!(!fetch.options().public_only);
        assert!(!crawl.options().public_only);
        assert!(!map.options().public_only);

        ctx.config.allow_local_mcp_batch_for_tests = false;
        assert!(matches!(
            fetch_public_document(&ctx, &fetch).await,
            Err(FetchError::InvalidInput(message)) if message == PublicRequestError::RuntimePolicyMismatch.to_string()
        ));
        for error in [
            crawl::crawl_public(&ctx, crawl).await.unwrap_err(),
            crawl::map_public(&ctx, map).await.unwrap_err(),
        ] {
            assert!(matches!(
                error.downcast_ref::<PublicRequestError>(),
                Some(PublicRequestError::RuntimePolicyMismatch)
            ));
        }
        let mut completed = Vec::new();
        let results = fetch_public_batch(Arc::new(ctx), vec![fetch], 4, |index, _| {
            completed.push(index)
        })
        .await;
        assert_eq!(completed, [0]);
        assert!(matches!(
            results.as_slice(),
            [(0, BatchItemResult::Failure(item))]
                if item.error == PublicRequestError::RuntimePolicyMismatch.to_string()
        ));
    }
}
