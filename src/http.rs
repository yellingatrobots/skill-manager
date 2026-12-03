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
fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(TIMEOUT))
        .build()
        .into()
}

pub fn get(url: &str) -> Result<Vec<u8>> {
    let mut response = agent()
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
}
