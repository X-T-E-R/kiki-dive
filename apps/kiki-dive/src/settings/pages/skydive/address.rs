//! What a relay's address and key must look like before they are tried.

use std::net::{IpAddr, Ipv4Addr};

/// The address as it is saved, without the slashes at its end.
///
/// # Errors
/// It is not an address keys may be sent to.
pub fn relay_address(typed: &str) -> Result<String, &'static str> {
    const MALFORMED: &str = "地址格式无效，请以 http:// 或 https:// 开头。";
    let typed = typed.trim();
    if typed.is_empty() {
        return Err("请输入服务地址。");
    }
    let (scheme, rest) = typed.split_once("://").ok_or(MALFORMED)?;
    let secure = scheme.eq_ignore_ascii_case("https");
    if !secure && !scheme.eq_ignore_ascii_case("http") {
        return Err(MALFORMED);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err("请勿在地址中嵌入账号或密码。");
    }
    let host = host_of(authority).ok_or(MALFORMED)?;
    if typed.chars().any(|c| c.is_whitespace() || c == '\\') {
        return Err(MALFORMED);
    }
    if rest.contains(['?', '#']) {
        return Err("请去掉地址末尾的查询参数或片段标记。");
    }
    if !secure && !is_local(host) {
        return Err("公网地址请使用 HTTPS；本机及局域网地址允许使用 HTTP。");
    }
    Ok(typed.trim_end_matches('/').to_owned())
}

/// The host of `host`, `host:port` or `[v6]:port`.
fn host_of(authority: &str) -> Option<&str> {
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, after) = inner.split_once(']')?;
        (host, after.strip_prefix(':').or(after.is_empty().then_some(""))?)
    } else {
        authority.split_once(':').unwrap_or((authority, ""))
    };
    let port_ok = port.is_empty() || port.parse::<u16>().is_ok();
    (!host.is_empty() && port_ok).then_some(host)
}

fn is_local(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => is_local_v4(v4),
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.to_ipv4_mapped().is_some_and(is_local_v4)
        }
        Err(_) => {
            let host = host.to_ascii_lowercase();
            host == "localhost" || host.ends_with(".local") || host.ends_with(".lan")
        }
    }
}

fn is_local_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || (a == 100 && b & 0xc0 == 64)
}

/// The key itself.
///
/// # Errors
/// More than a key was pasted, or less.
pub fn relay_key(typed: &str) -> Result<String, &'static str> {
    let key = typed.trim();
    if key.is_empty() {
        return Err("请输入密钥。");
    }
    if key.chars().any(char::is_whitespace) {
        return Err("只粘贴密钥本身，去掉前缀和空格。");
    }
    if key.chars().count() < 4 {
        return Err("密钥长度过短，请检查是否粘贴完整。");
    }
    Ok(key.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_saved_without_its_last_slash() {
        assert_eq!(
            relay_address(" https://relay.example.com/v1/ ").as_deref(),
            Ok("https://relay.example.com/v1")
        );
    }

    #[test]
    fn plain_http_stays_at_home() {
        for local in [
            "http://localhost:8080",
            "http://127.0.0.1:1",
            "http://192.168.1.4",
            "http://100.64.0.1",
            "http://[::1]:9000",
            "http://[fd00::1]",
            "http://nas.lan",
        ] {
            assert!(relay_address(local).is_ok(), "{local}");
        }
        for public in ["http://relay.example.com", "http://8.8.8.8", "http://100.128.0.1"] {
            assert!(relay_address(public).is_err(), "{public}");
        }
    }

    #[test]
    fn an_address_carries_nothing_else() {
        for bad in [
            "",
            "relay.example.com",
            "ftp://relay.example.com",
            "https://",
            "https://user:pass@relay.example.com",
            "https://relay.example.com?key=1",
            "https://relay.example.com/#a",
            "https://relay example.com",
            "https://relay.example.com:port",
        ] {
            assert!(relay_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_key_is_only_the_key() {
        assert_eq!(relay_key(" abcd1234 ").as_deref(), Ok("abcd1234"));
        for bad in ["", "Bearer abcd1234", "abc"] {
            assert!(relay_key(bad).is_err(), "{bad}");
        }
    }
}
