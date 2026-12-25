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

/// Keep invalid settings distinct from a direct connection. Never include the
/// raw registry value (it may contain credentials) in an error.
pub type ProxyResult = Result<Option<ureq::Proxy>, &'static str>;

pub struct ProxySetting {
    pub https: ProxyResult,
    /// Separate pool only when Windows specifies a different HTTP route.
    pub http: Option<ProxyResult>,
}

impl ProxySetting {
    /// Resolve the setting from the environment and, on Windows, the system's
    /// Internet Settings.
    pub fn resolve() -> Self {
        #[cfg(windows)]
        {
            const ENV: [&str; 3] = ["ALL_PROXY", "HTTPS_PROXY", "HTTP_PROXY"];
            // Windows environment variable names are case insensitive.
            if !ENV
                .iter()
                .any(|name| std::env::var(name).is_ok_and(|v| ureq::Proxy::new(&v).is_ok()))
            {
                return windows_system_proxy().unwrap_or(Self {
                    https: Ok(None),
                    http: None,
                });
            }
        }
        Self {
            https: Ok(ureq::Proxy::try_from_env()),
            http: None,
        }
    }

    #[cfg(any(windows, test))]
    fn from_server(raw: &str, no_proxy: &[&str]) -> Self {
        let https = normalize_proxy_server(raw, true);
        let http = normalize_proxy_server(raw, false);
        let build = |uri: Option<String>| uri.map(|u| proxy_from_uri(&u, no_proxy)).transpose();
        let http = (http != https).then(|| build(http));
        Self {
            https: build(https),
            http,
        }
    }
}

/// The proxy Windows is set to, if it is on.
#[cfg(windows)]
fn windows_system_proxy() -> Option<ProxySetting> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;

    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings", KEY_READ)
        .ok()?;
    if key.get_value::<u32, _>("ProxyEnable").unwrap_or(0) != 1 {
        return None;
    }
    let raw = key.get_value::<String, _>("ProxyServer").ok()?;
    // NO_PROXY, when set, replaces the system's bypass list, as in ureq.
    let (list, separator) = match std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")) {
        Ok(list) => (list, ','),
        Err(_) => (key.get_value::<String, _>("ProxyOverride").unwrap_or_default(), ';'),
    };
    let no_proxy: Vec<&str> = list
        .split(separator)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "<local>")
        .collect();
    Some(ProxySetting::from_server(&raw, &no_proxy))
}

/// Turn Windows' `ProxyServer` value into the URI ureq can read.
///
/// Windows stores a bare `host:port`, a URI that already carries its scheme, or
/// one entry per destination protocol (`http=host:port;https=host:port`).
/// WFSim uses HTTPS, but a custom server may use HTTP.
#[cfg(any(windows, test))]
fn normalize_proxy_server(raw: &str, secure: bool) -> Option<String> {
    let mut https = None;
    let mut http = None;
    let mut socks = None;
    let mut bare = None;
    for part in raw.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('=') {
            // An '=' inside a URL or user:password@host is not a scheme map.
            Some((key, value)) if !key.contains([':', '@', '/']) => {
                let value = value.trim();
                if value.is_empty() {
                    continue;
                }
                match key.trim().to_ascii_lowercase().as_str() {
                    "https" => https.get_or_insert(value),
                    "http" => http.get_or_insert(value),
                    "socks" | "socks4" | "socks5" => socks.get_or_insert(value),
                    _ => continue,
                };
            }
            _ => {
                bare.get_or_insert(part);
            }
        }
    }
    let selected = if secure { https.or(http) } else { http };
    let Some(value) = selected.or(bare) else {
        return socks.map(|s| format!("socks://{s}"));
    };
    Some(if value.contains("://") {
        value.to_string()
    } else {
        format!("http://{value}")
    })
}

/// Build a proxy from a URI, with the bypass list attached.
#[cfg(any(windows, test))]
fn proxy_from_uri(uri: &str, no_proxy: &[&str]) -> Result<ureq::Proxy, &'static str> {
    const INVALID: &str = "Windows 系统代理地址无效，请检查代理设置后重启";
    let proxy = ureq::Proxy::new(uri).map_err(|_| INVALID)?;
    // With socks-proxy disabled ureq panics on an explicit SOCKS connection.
    if !matches!(proxy.protocol(), ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https) {
        return Err("不支持 SOCKS 系统代理，请配置 HTTP 或 HTTPS 代理后重启");
    }
    let mut builder = ureq::Proxy::builder(proxy.protocol())
        .host(proxy.host())
        .port(proxy.port());
    if let Some(user) = proxy.username() {
        builder = builder.username(user);
    }
    if let Some(pass) = proxy.password() {
        builder = builder.password(pass);
    }
    for entry in no_proxy {
        builder = builder.no_proxy(entry);
    }
    builder.build().map_err(|_| INVALID)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_proxy_points_at_the_real_host() {
        let settings = ProxySetting::from_server("http://127.0.0.1:12450", &["wfsim.app", "*.local"]);
        assert!(settings.http.is_none());
        let proxy = settings.https.unwrap().unwrap();
        assert_eq!((proxy.host(), proxy.port()), ("127.0.0.1", 12450));
        assert!(proxy.is_no_proxy(&"https://wfsim.app/api".parse().unwrap()));
        assert!(!proxy.is_no_proxy(&"https://example.com/".parse().unwrap()));
        let auth = ProxySetting::from_server("https://user:a=b@proxy.example:8443", &[]);
        let proxy = auth.https.unwrap().unwrap();
        assert_eq!(proxy.protocol(), ureq::ProxyProtocol::Https);
        assert_eq!((proxy.username(), proxy.password()), (Some("user"), Some("a=b")));
        assert!(!proxy.is_no_proxy(&"https://wfsim.app/api".parse().unwrap()));
    }

    #[test]
    fn selects_per_protocol_proxy() {
        let settings = ProxySetting::from_server("http=127.0.0.1:8080;https=127.0.0.1:8443", &[]);
        assert_eq!(settings.https.unwrap().unwrap().port(), 8443);
        assert_eq!(settings.http.unwrap().unwrap().unwrap().port(), 8080);
        let mixed = ProxySetting::from_server("http=127.0.0.1:8080;socks=127.0.0.1:1080", &[]);
        assert_eq!(mixed.https.unwrap().unwrap().port(), 8080);
    }

    #[test]
    fn rejects_socks_without_silently_connecting_directly() {
        assert!(ProxySetting::from_server("", &[]).https.unwrap().is_none());
        assert!(ProxySetting::from_server("socks=127.0.0.1:1080", &[]).https.is_err());
        let error = ProxySetting::from_server("socks5://user:secret@127.0.0.1:1080", &[])
            .https
            .unwrap_err();
        assert!(error.contains("SOCKS") && !error.contains("secret"));
    }
}
