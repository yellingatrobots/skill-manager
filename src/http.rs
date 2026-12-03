//! The minimum HTTPS client the well-known transport needs.

use crate::error::{Error, Result};
use std::time::Duration;

const USER_AGENT: &str = concat!("skill-manager/", env!("CARGO_PKG_VERSION"));
const BODY_BYTES_MAX: u64 = 64 * 1024 * 1024;
/// End to end, DNS lookup through the last body byte. The library default is
/// no timeout at all; five minutes still lets a full body through at about
/// 2 Mbit/s.
const TIMEOUT: Duration = Duration::from_secs(300);

/// Every hop is HTTPS: a redirect to plain HTTP fails instead of being followed.
fn agent(url: &str) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(!is_test_endpoint(url))
        .timeout_global(Some(TIMEOUT))
        .build()
        .into()
}

/// Tests serve archives over plain HTTP from a loopback address. No build that
/// ships accepts one: an index could otherwise point a request at a local service.
fn is_test_endpoint(url: &str) -> bool {
    cfg!(test) && is_loopback_http(url)
}

/// Whether `url` is plain HTTP to a literal loopback address.
fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let address = authority
        .parse::<std::net::SocketAddr>()
        .map(|socket| socket.ip())
        .or_else(|_| {
            authority
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
        });
    address.is_ok_and(|address| address.is_loopback())
}

pub fn get(url: &str) -> Result<Vec<u8>> {
    let mut response = agent(url)
        .get(url)
        .header("user-agent", USER_AGENT)
        .call()
        .map_err(|error| Error::Network(format!("GET {url}: {error}")))?;
    let body = response
        .body_mut()
        .with_config()
        .limit(BODY_BYTES_MAX)
        .read_to_vec()
        .map_err(|error| Error::Network(format!("GET {url}: {error}")))?;
    assert!(
        u64::try_from(body.len()).is_ok_and(|length| length <= BODY_BYTES_MAX),
        "a body is read within its limit"
    );
    Ok(body)
}

pub fn get_string(url: &str) -> Result<String> {
    String::from_utf8(get(url)?)
        .map_err(|_| Error::Network(format!("GET {url}: response is not valid UTF-8")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An index may name an archive by absolute URL; a plain-HTTP one is
    /// refused before any connection is made.
    #[test]
    fn refuses_plain_http_without_connecting() {
        let error = get("http://skill-manager.invalid/a.tar.gz")
            .unwrap_err()
            .to_string();
        assert!(error.contains("https only"), "{error}");
    }

    #[test]
    fn only_a_literal_loopback_address_counts_as_a_test_endpoint() {
        for url in [
            "http://127.0.0.1:8080/a",
            "http://127.0.0.1/",
            "http://[::1]:8080/a",
            "http://[::1]",
        ] {
            assert!(is_loopback_http(url), "{url}");
        }
        for url in [
            "https://127.0.0.1/",
            "http://localhost:8080/",
            "http://127.0.0.1.example.test/",
            "http://127.0.0.1@example.test/",
            "http://example.test@127.0.0.1/",
            "http://192.168.0.1/",
            "HTTP://127.0.0.1/",
        ] {
            assert!(!is_loopback_http(url), "{url}");
        }
    }
}
