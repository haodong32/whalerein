//! Shared HTTP(S) endpoint checks for the Hub and the desktop Host.
//!
//! The endpoint grammar had been re-implemented in Core, the Hub, the desktop
//! Host and the desktop UI. The Hub is the lower crate that the desktop Host
//! already depends on, so the authority-level checks both host runtimes share
//! live here. Callers add their own scope rules: the Hub accepts origins only,
//! while the desktop opener and UI also accept paths, queries and fragments.

use reqwest::Url;

/// Which plain-HTTP loopback hosts a caller accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackHttp {
    /// HTTPS only.
    Forbidden,
    /// Plain HTTP only for `127.0.0.1`.
    AddressOnly,
    /// Plain HTTP for `127.0.0.1`, `localhost` and `[::1]`.
    Aliases,
}

/// Why a shared HTTP(S) endpoint check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpUrlError {
    /// The value is not a well-formed URL after its authority.
    Invalid,
    /// The value has no non-empty authority or host.
    MissingHost,
    /// The scheme is not HTTPS and plain HTTP is not allowed for the host.
    Insecure,
    /// The authority embeds a username or password.
    Credentials,
    /// The URL carries an explicit port 0.
    ZeroPort,
}

/// Parse one HTTP(S) endpoint and apply the rules every Host shares.
///
/// The caller owns the scope rules. This function only enforces the parts that
/// must never drift between hosts: a well-formed authority, HTTPS or an
/// allowed loopback HTTP host, no embedded credentials and no port 0.
pub fn validate_http_endpoint(value: &str, loopback: LoopbackHttp) -> Result<Url, HttpUrlError> {
    if !has_authority(value) {
        return Err(HttpUrlError::MissingHost);
    }
    let url = Url::parse(value).map_err(|_| HttpUrlError::Invalid)?;
    let host = url.host_str().ok_or(HttpUrlError::MissingHost)?;
    let http_allowed = match loopback {
        LoopbackHttp::Forbidden => false,
        LoopbackHttp::AddressOnly => host == "127.0.0.1",
        LoopbackHttp::Aliases => is_loopback_host(host),
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && http_allowed) {
        return Err(HttpUrlError::Insecure);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(HttpUrlError::Credentials);
    }
    if url.port() == Some(0) {
        return Err(HttpUrlError::ZeroPort);
    }
    Ok(url)
}

/// Whether `host` is a loopback alias accepted by a local fixture.
pub fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// Whether the raw value names an authority after `scheme://`.
///
/// The `url` crate normalizes `https:///path` to host `path`, so the raw
/// string must be checked before parsing or a malformed URL silently becomes
/// a different endpoint.
fn has_authority(value: &str) -> bool {
    value.split_once("://").is_some_and(|(_, rest)| {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        !authority.is_empty() && !authority.starts_with(':')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_rules_are_shared_across_hosts() {
        for value in [
            "https://account.test",
            "HTTPS://Account.Test",
            "https://account.test:8443/path?x=1#frag",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            let policy = if value.starts_with("http://") {
                LoopbackHttp::Aliases
            } else {
                LoopbackHttp::Forbidden
            };
            assert!(
                validate_http_endpoint(value, policy).is_ok(),
                "shared endpoint vector was rejected: {value:?}"
            );
        }
        for (value, error) in [
            ("https://", HttpUrlError::MissingHost),
            ("https:///path", HttpUrlError::MissingHost),
            ("https://:443/path", HttpUrlError::MissingHost),
            ("https:/example.test", HttpUrlError::MissingHost),
            ("mailto:ops@example.test", HttpUrlError::MissingHost),
            ("https://example.test:65536", HttpUrlError::Invalid),
            ("ftp://example.test", HttpUrlError::Insecure),
            ("http://account.test", HttpUrlError::Insecure),
            ("https://user@example.test", HttpUrlError::Credentials),
            ("https://user:pass@example.test", HttpUrlError::Credentials),
            ("https://example.test:0", HttpUrlError::ZeroPort),
        ] {
            assert_eq!(
                validate_http_endpoint(value, LoopbackHttp::Forbidden),
                Err(error),
                "unexpected shared endpoint result for {value:?}"
            );
        }
        assert_eq!(
            validate_http_endpoint("http://localhost:8080", LoopbackHttp::AddressOnly),
            Err(HttpUrlError::Insecure)
        );
        assert_eq!(
            validate_http_endpoint("http://127.0.0.1:8080", LoopbackHttp::Forbidden),
            Err(HttpUrlError::Insecure)
        );
    }
}
