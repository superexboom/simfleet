// SPDX-License-Identifier: AGPL-3.0-or-later
//! The proxy the site and download agents should use.
//!
//! ureq's `win-system-proxy` reads the `ProxyServer` value Windows keeps in
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings` and always
//! puts `http://` in front of it. Windows accepts a value that already carries
//! its scheme (`http://127.0.0.1:12450`, which SakuraCat writes), and ureq then
//! reads `http://http://127.0.0.1:12450` as a proxy on the host `http`: the
//! name lookup fails with "no such host is known" (os error 11001) and no
//! request is ever made. We read that value ourselves, fix it up, and hand ureq
//! the finished proxy.
//!
//! An env proxy (`ALL_PROXY`, `HTTPS_PROXY`, ...) stays ureq's business: its
//! value is a URI already, and letting ureq read it keeps its own `NO_PROXY`
//! handling.

/// What to put in an agent's proxy setting.
pub enum ProxySetting {
    /// Leave ureq's own lookup in place: an environment proxy it reads itself,
    /// or no proxy at all.
    Default,
    /// Set it explicitly: `Some` for a proxy, `None` for a direct connection.
    Explicit(Option<ureq::Proxy>),
}

impl ProxySetting {
    /// Resolve the setting from the environment and, on Windows, the system's
    /// Internet Settings.
    pub fn resolve() -> ProxySetting {
        // A parseable env proxy is already a URI and ureq applies its NO_PROXY
        // to it: leave the whole lookup to ureq.
        const ENV: [&str; 6] = ["ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"];
        if ENV.iter().any(|name| std::env::var(name).is_ok_and(|v| ureq::Proxy::new(&v).is_ok())) {
            return ProxySetting::Default;
        }
        #[cfg(windows)]
        {
            ProxySetting::Explicit(windows_system_proxy())
        }
        #[cfg(not(windows))]
        ProxySetting::Default
    }

    /// Apply the setting to an agent's configuration builder.
    pub fn apply(&self, builder: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
        match self {
            ProxySetting::Default => builder,
            ProxySetting::Explicit(proxy) => builder.proxy(proxy.clone()),
        }
    }
}

/// The proxy Windows is set to, if it is on.
#[cfg(windows)]
fn windows_system_proxy() -> Option<ureq::Proxy> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;

    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings", KEY_READ)
        .ok()?;
    if key.get_value::<u32, _>("ProxyEnable").unwrap_or(0) != 1 {
        return None;
    }
    let raw = key.get_value::<String, _>("ProxyServer").ok()?;
    let uri = normalize_proxy_server(&raw)?;
    // NO_PROXY, when set, replaces the system's bypass list, as in ureq.
    let (list, separator) = match std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")) {
        Ok(list) => (list, ','),
        Err(_) => (key.get_value::<String, _>("ProxyOverride").unwrap_or_default(), ';'),
    };
    let no_proxy: Vec<&str> = list.split(separator).map(str::trim).filter(|s| !s.is_empty() && *s != "<local>").collect();
    proxy_from_uri(&uri, &no_proxy)
}

/// Turn Windows' `ProxyServer` value into the URI ureq can read.
///
/// Windows stores a bare `host:port`, a URI that already carries its scheme, or
/// one entry per protocol (`http=host:port;https=host:port`). simfleet only
/// speaks HTTPS, so the `https` entry wins, then `http`; a bare value stands for
/// both. `None` when nothing usable is there (empty, or only a SOCKS proxy,
/// which ureq does not support here).
#[cfg(any(windows, test))]
fn normalize_proxy_server(raw: &str) -> Option<String> {
    let mut https = None;
    let mut http = None;
    let mut bare = None;
    for part in raw.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('=') {
            Some((key, value)) => {
                let value = value.trim();
                if value.is_empty() {
                    continue;
                }
                match key.trim().to_ascii_lowercase().as_str() {
                    "https" => https.get_or_insert(value),
                    "http" => http.get_or_insert(value),
                    _ => continue,
                };
            }
            None => {
                bare.get_or_insert(part);
            }
        }
    }
    let value = https.or(http).or(bare)?;
    Some(if value.contains("://") { value.to_string() } else { format!("http://{value}") })
}

/// Build a proxy from a URI, with the bypass list attached.
#[cfg(any(windows, test))]
fn proxy_from_uri(uri: &str, no_proxy: &[&str]) -> Option<ureq::Proxy> {
    let parsed: ureq::http::Uri = uri.parse().ok()?;
    let protocol: ureq::ProxyProtocol = parsed.scheme_str()?.try_into().ok()?;
    let authority = parsed.authority()?;
    let host = authority.host();
    // `Authority::host` keeps IPv6 literals unbracketed; the builder's URI does
    // need the brackets.
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
    let default_port = if parsed.scheme_str() == Some("https") { 443 } else { 80 };
    let mut builder = ureq::Proxy::builder(protocol)
        .host(&host)
        .port(authority.port_u16().unwrap_or(default_port));
    for entry in no_proxy {
        builder = builder.no_proxy(entry);
    }
    builder.build().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_scheme_that_is_already_there() {
        assert_eq!(normalize_proxy_server("http://127.0.0.1:12450").as_deref(), Some("http://127.0.0.1:12450"));
        assert_eq!(normalize_proxy_server("https://proxy.example:8443").as_deref(), Some("https://proxy.example:8443"));
    }

    #[test]
    fn prefixes_a_bare_host_port() {
        assert_eq!(normalize_proxy_server("127.0.0.1:12450").as_deref(), Some("http://127.0.0.1:12450"));
        assert_eq!(normalize_proxy_server(" proxy.example:3128 ").as_deref(), Some("http://proxy.example:3128"));
    }

    #[test]
    fn picks_https_then_http_from_per_protocol_list() {
        assert_eq!(normalize_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443").as_deref(), Some("http://127.0.0.1:8443"));
        assert_eq!(normalize_proxy_server("http=127.0.0.1:8080;socks=127.0.0.1:1080").as_deref(), Some("http://127.0.0.1:8080"));
    }

    #[test]
    fn rejects_empty_or_socks_only() {
        assert_eq!(normalize_proxy_server(""), None);
        assert_eq!(normalize_proxy_server("socks=127.0.0.1:1080"), None);
    }

    #[test]
    fn built_proxy_points_at_the_real_host() {
        let proxy = proxy_from_uri("http://127.0.0.1:12450", &[]).expect("proxy");
        assert_eq!(proxy.host(), "127.0.0.1");
        assert_eq!(proxy.port(), 12450);
    }

    #[test]
    fn built_proxy_attaches_no_proxy_entries() {
        let proxy = proxy_from_uri("http://127.0.0.1:12450", &["wfsim.app", "*.local"]).expect("proxy");
        let site: ureq::http::Uri = "https://wfsim.app/api".parse().unwrap();
        let other: ureq::http::Uri = "https://example.com/".parse().unwrap();
        assert!(proxy.is_no_proxy(&site));
        assert!(!proxy.is_no_proxy(&other));
        let empty = proxy_from_uri("http://127.0.0.1:12450", &[]).expect("proxy");
        assert!(!empty.is_no_proxy(&site));
    }
}
