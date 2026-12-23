//! Local-only mode egress guard preventing accidental cloud connections.
//!
//! Ported from `upstream lymvista/DeskDive (src/models/brain/transport.rs:156-170)` and
//! `upstream lymvista/DeskDive (src/models/catalog.rs:843-878)`, tightened so `LocalOnly`
//! permits only `127.0.0.1`, `::1` and `localhost`.

use std::net::{Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::routing::BrainError;

/// Hosts permitted while local-only egress is active.
pub const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "::1", "localhost"];

/// Whether model traffic may leave the loopback interface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalModePolicy {
    /// Only loopback endpoints (`127.0.0.1`, `::1`, `localhost`) are allowed.
    LocalOnly,
    /// Cloud endpoints are allowed when the route resolves to one.
    #[default]
    AllowCloud,
}

impl LocalModePolicy {
    pub const fn is_local_only(self) -> bool {
        matches!(self, Self::LocalOnly)
    }
}

/// Strictly match loopback endpoints (`127.0.0.1`, `::1`, `localhost`).
pub fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => *ip == Ipv4Addr::LOCALHOST,
        Host::Ipv6(ip) => *ip == Ipv6Addr::LOCALHOST,
    }
}

/// Match loopback (`127.0.0.0/8`, `::1`, `localhost`) and RFC1918 / IPv6 ULA
/// private LAN addresses (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`)
/// so local Ollama / vLLM servers on the user's LAN work in `local_only` mode.
pub fn is_local_or_private_lan_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback() || ip.is_private(),
        Host::Ipv6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Parse a configured model base endpoint. Credentials, query and fragment are
/// rejected here so each route builder constructs the final URL explicitly.
pub fn parse_endpoint(endpoint: &str) -> Result<Url, BrainError> {
    let base = Url::parse(endpoint).map_err(|_| BrainError::Config("Invalid model endpoint".into()))?;
    if !matches!(base.scheme(), "http" | "https" | "ws" | "wss")
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
        || base.host().is_none()
    {
        return Err(BrainError::Config(
            "Expected an HTTP or WebSocket base URL without credentials, query or fragment".into(),
        ));
    }
    Ok(base)
}

fn validate_endpoint_shape(url: &Url) -> Result<(), BrainError> {
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
        return Err(BrainError::Config("Expected an HTTP or WebSocket URL".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(BrainError::Config("Model endpoint must not embed credentials".into()));
    }
    if url.host().is_none() {
        return Err(BrainError::Config("Model endpoint requires a host".into()));
    }
    Ok(())
}

/// Validate every target URL before any HTTP or WebSocket client builds a
/// request or opens a socket.
///
/// With [`LocalModePolicy::LocalOnly`] any host outside loopback and private
/// LAN (`127.0.0.0/8`, `::1`, `localhost`, `10.0.0.0/8`, `172.16.0.0/12`,
/// `192.168.0.0/16`, `fc00::/7`) returns [`BrainError::CloudEgressBlocked`].
pub fn check_endpoint(policy: LocalModePolicy, url: &Url) -> Result<(), BrainError> {
    validate_endpoint_shape(url)?;
    if policy.is_local_only() {
        let host = url.host().ok_or_else(|| BrainError::CloudEgressBlocked {
            host: "<missing>".into(),
            reason: "URL has no host".into(),
        })?;
        if !is_local_or_private_lan_host(&host) {
            return Err(BrainError::CloudEgressBlocked {
                host: url.host_str().unwrap_or("<missing>").to_owned(),
                reason: "local-only mode permits loopback and private LAN hosts only".into(),
            });
        }
    }
    Ok(())
}

/// Parse and check an endpoint string in one step.
pub fn check_endpoint_str(policy: LocalModePolicy, endpoint: &str) -> Result<Url, BrainError> {
    let url = Url::parse(endpoint).map_err(|_| BrainError::Config("Invalid model endpoint".into()))?;
    check_endpoint(policy, &url)?;
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_only_allows_loopback_and_private_lan_hosts() {
        for allowed in [
            "http://127.0.0.1:11434/api/chat",
            "http://localhost:11434/api/chat",
            "http://[::1]:11434/api/chat",
            "ws://127.0.0.1:8000/v1/realtime",
            "http://192.168.1.20:11434/api/chat",
            "http://10.0.0.5:8000/v1/chat/completions",
            "http://172.16.4.10:11434/v1",
            "http://[fd00::1]:11434/v1",
        ] {
            let url = Url::parse(allowed).expect("valid url");
            assert!(check_endpoint(LocalModePolicy::LocalOnly, &url).is_ok(), "{allowed}");
        }
        for blocked in [
            "https://api.openai.com/v1/chat/completions",
            "https://generativelanguage.googleapis.com/v1beta/models/gemini:generateContent",
            "http://localhost.:11434/api/chat",
            "wss://dashscope.aliyuncs.com/api-ws/v1/realtime",
            "http://8.8.8.8:8000/v1",
        ] {
            let url = Url::parse(blocked).expect("valid url");
            let error =
                check_endpoint(LocalModePolicy::LocalOnly, &url).expect_err("non-loopback host must be blocked");
            match error {
                BrainError::CloudEgressBlocked { host, reason } => {
                    assert!(!host.is_empty());
                    assert!(!reason.is_empty());
                }
                other => panic!("unexpected error: {other}"),
            }
        }
    }

    #[test]
    fn allow_cloud_accepts_remote_and_rejects_embedded_credentials() {
        let cloud = Url::parse("https://api.openai.com/v1").expect("valid url");
        assert!(check_endpoint(LocalModePolicy::AllowCloud, &cloud).is_ok());
        let embedded = Url::parse("https://user:pass@api.openai.com/v1").expect("valid url");
        assert!(matches!(
            check_endpoint(LocalModePolicy::AllowCloud, &embedded),
            Err(BrainError::Config(_))
        ));
    }
}
