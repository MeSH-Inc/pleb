//! Where a host name chosen by a page leads.
//!
//! The URL rules in [`crate::policy`] judge a host by its spelling. A site can also send pleb to
//! an ordinary name whose DNS entry points at this computer or its network, so a name the caller
//! did not give is looked up before it is used.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Result;
use url::Url;

use super::{unbracket_host, TransportError, TransportErrorKind};
use crate::policy::source::{leads_to_local, reaches_same_kind};

/// Whether `url` is on the host the caller named, whose address is the caller's choice.
pub(super) fn is_named(url: &Url, named_host: &str) -> bool {
    url.host_str()
        .is_some_and(|host| trimmed(host).eq_ignore_ascii_case(trimmed(named_host)))
}

fn trimmed(host: &str) -> &str {
    unbracket_host(host).trim_end_matches('.')
}

pub(super) fn blocked(url: &Url) -> anyhow::Error {
    anyhow::Error::new(TransportError::new(
        TransportErrorKind::RedirectBlocked,
        format!("blocked unsafe redirect to {url}: its host leads to a local or private address"),
    ))
}

/// The addresses of `url`'s host, if a page on `named_host` may send pleb there.
///
/// `None` means the host is the named one, or could not be looked up. A name that this computer
/// cannot look up does not lead to it, and a proxy may still know the name.
pub(super) async fn check(
    url: &Url,
    named_host: &str,
    timeout: Duration,
) -> Result<Option<Vec<SocketAddr>>> {
    if is_named(url, named_host) {
        return Ok(None);
    }
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return Err(blocked(url));
    };
    let work = async {
        let found = look_up(host, port).await;
        if !leads_to_local(&found) {
            return Ok((!found.is_empty()).then_some(found));
        }
        // On a private network, one of its hosts may send pleb to another.
        if reaches_same_kind(&look_up(named_host, port).await, &found) {
            return Ok(Some(found));
        }
        Err(blocked(url))
    };
    tokio::time::timeout(timeout, work).await.map_err(|_| {
        anyhow::Error::new(TransportError::new(
            TransportErrorKind::Timeout,
            format!("DNS lookup of {host} timed out after {timeout:?}"),
        ))
    })?
}

async fn look_up(host: &str, port: u16) -> Vec<SocketAddr> {
    #[cfg(test)]
    if let Some(ip) = tests::answer(host) {
        return vec![(ip, port).into()];
    }
    tokio::net::lookup_host((trimmed(host), port))
        .await
        .map(Iterator::collect)
        .unwrap_or_default()
}

#[cfg(test)]
pub(super) mod tests {
    use std::net::IpAddr;

    use super::*;
    use crate::transport::{transport_error_kind, RequestHeaderOptions, TransportClient};

    /// Tests cannot rely on DNS, so names under `.lookup.test` get these answers.
    pub(super) fn answer(host: &str) -> Option<IpAddr> {
        let (label, _) = host.strip_suffix(".lookup.test")?.split_once('-')?;
        let ip = match label {
            "public" => "93.184.216.34",
            "loopback" => "127.0.0.1",
            "private" => "10.1.2.3",
            "metadata" => "169.254.169.254",
            _ => panic!("no answer for {host}"),
        };
        Some(ip.parse().unwrap())
    }

    async fn allowed(named: &str, target: &str) -> bool {
        let url = Url::parse(&format!("http://{target}/")).unwrap();
        match check(&url, named, Duration::from_secs(5)).await {
            Ok(_) => true,
            Err(err) => {
                assert_eq!(
                    transport_error_kind(&err),
                    Some(TransportErrorKind::RedirectBlocked),
                    "{err}"
                );
                false
            }
        }
    }

    #[tokio::test]
    async fn a_page_reaches_a_local_address_only_from_the_same_kind_of_host() {
        let kinds = ["public", "loopback", "private", "metadata"];
        for from in kinds {
            for to in kinds {
                let ok = allowed(
                    &format!("{from}-a.lookup.test"),
                    &format!("{to}-b.lookup.test"),
                )
                .await;
                assert_eq!(ok, to == "public" || from == to, "{from} to {to}");
            }
        }
        // The caller chose the named host, wherever it leads and however it is written.
        assert!(allowed("loopback-a.lookup.test", "LOOPBACK-A.lookup.test.").await);
        // Addresses need no lookup, but follow the same rule.
        assert!(!allowed("public-a.lookup.test", "127.0.0.1").await);
        assert!(!allowed("public-a.lookup.test", "[::1]").await);
        assert!(!allowed("public-a.lookup.test", "[::ffff:127.0.0.1]").await);
    }

    #[tokio::test]
    async fn a_url_chosen_by_a_page_is_checked_before_any_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let options = RequestHeaderOptions {
            named_host: Some("public-a.lookup.test".into()),
            ..Default::default()
        };
        let storage = std::env::temp_dir().join(format!("pleb-destination-{}", std::process::id()));
        let timeout = Duration::from_secs(5);
        for client in [
            TransportClient::new_direct(&storage, None, timeout).unwrap(),
            TransportClient::new_http1(None, timeout).unwrap(),
        ] {
            let err = client
                .get_with_request_options(&url, timeout, 1024, &options)
                .await
                .unwrap_err();
            assert_eq!(
                transport_error_kind(&err),
                Some(TransportErrorKind::RedirectBlocked),
                "{}: {err}",
                client.transport_name()
            );
            let url = Url::parse(&url).unwrap();
            assert!(client
                .check_destination(&url, "public-a.lookup.test")
                .await
                .is_err());
        }
        let _ = std::fs::remove_dir_all(&storage);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    }
}
