use std::ffi::OsString;
use std::net::IpAddr;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use http::{HeaderValue, Uri};
use hyper_util::client::legacy::connect::proxy::{SocksV5, Tunnel};
use kube::{Config, config::KubeconfigError};
use percent_encoding::percent_decode_str;

const SOCKS5_DEFAULT_PORT: u16 = 1080;

pub(super) fn check_env() -> Vec<String> {
    check_env_with(|name| std::env::var(name).ok())
}

fn check_env_with(env: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut warnings = Vec::new();
    for name in ["NO_PROXY", "no_proxy"] {
        let Some(value) = env(name) else {
            continue;
        };
        let dropped = count_unrecognized(&value);
        if dropped > 0 {
            warnings.push(dropped_warning(name, dropped));
        }
        if name == "NO_PROXY" && !value.trim().is_empty() {
            break;
        }
    }
    warnings
}

fn dropped_warning(name: &str, dropped: usize) -> String {
    let (entries, are) = if dropped == 1 {
        ("entry", "is")
    } else {
        ("entries", "are")
    };
    format!("{name}: ignoring {dropped} {entries} that {are} not a host, IP address or CIDR range")
}

fn count_unrecognized(value: &str) -> usize {
    if value.is_empty() || value.trim() == "*" {
        return 0;
    }
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty() && *entry != "*" && !is_valid_entry(entry))
        .count()
}

fn is_valid_entry(entry: &str) -> bool {
    entry.parse::<ipnet::IpNet>().is_ok()
        || entry.parse::<IpAddr>().is_ok()
        || entry.parse::<Uri>().is_ok_and(|uri| uri.host().is_some())
}

pub(super) fn apply(
    config: &mut Config,
    explicit_proxy: Option<&str>,
) -> Result<(), KubeconfigError> {
    config.proxy_url = resolve_proxy(&config.cluster_url, explicit_proxy, |name| {
        std::env::var(name).ok()
    })?;
    Ok(())
}

pub(crate) fn resolve_env(target: &Uri) -> Result<Option<Uri>, String> {
    resolve_env_with(target, |name| std::env::var_os(name))
}

fn resolve_env_with(
    target: &Uri,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<Uri>, String> {
    let Some(raw) = select_env_proxy(target, env)? else {
        return Ok(None);
    };
    raw.parse::<Uri>()
        .map(Some)
        .map_err(|_| "invalid proxy URL in environment".to_string())
}

pub(crate) fn basic_auth_header(proxy: &Uri) -> Result<Option<HeaderValue>> {
    if let Some(authority) = proxy.authority()
        && let Some((userinfo, _)) = authority.as_str().split_once('@')
    {
        let (raw_user, raw_pass) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let mut credentials = percent_decode_str(raw_user).collect::<Vec<u8>>();
        credentials.push(b':');
        credentials.extend(percent_decode_str(raw_pass));
        let mut header: HeaderValue = format!("Basic {}", STANDARD.encode(credentials)).parse()?;
        header.set_sensitive(true);
        return Ok(Some(header));
    }
    Ok(None)
}

fn parse_explicit_port(proxy: &Uri) -> Result<Option<u16>> {
    let authority = proxy
        .authority()
        .context("proxy URL is missing a host")?
        .as_str();
    let hostport = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    let port_str = if let Some(rest) = hostport.strip_prefix('[') {
        let Some((_, suffix)) = rest.split_once(']') else {
            bail!("proxy URL has an invalid IPv6 host");
        };
        if suffix.is_empty() {
            None
        } else if let Some(port) = suffix.strip_prefix(':') {
            Some(port)
        } else {
            bail!("proxy URL has an invalid authority");
        }
    } else if let Some((_, port)) = hostport.split_once(':') {
        Some(port)
    } else {
        None
    };
    match port_str {
        None => Ok(None),
        Some(raw) => {
            ensure!(!raw.is_empty(), "proxy URL has an empty port");
            let port = raw
                .parse::<u16>()
                .context("proxy URL has an invalid port")?;
            Ok(Some(port))
        }
    }
}

pub(crate) fn strip_userinfo(proxy: &Uri) -> Result<Uri> {
    let scheme = proxy
        .scheme_str()
        .context("proxy URL is missing a scheme")?
        .to_ascii_lowercase();
    let host = proxy
        .host()
        .filter(|h| !h.is_empty())
        .context("proxy URL is missing a host")?;
    let port = parse_explicit_port(proxy)?;
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let authority = match port {
        Some(port) => format!("{host_part}:{port}"),
        None => host_part,
    };
    format!("{scheme}://{authority}")
        .parse::<Uri>()
        .context("building normalized proxy URL")
}

pub(crate) fn tunnel_with_auth<C>(proxy: &Uri, connector: Tunnel<C>) -> Result<Tunnel<C>> {
    if let Some(header) = basic_auth_header(proxy)? {
        return Ok(connector.with_auth(header));
    }
    Ok(connector)
}

pub(crate) fn normalize_socks5_proxy(proxy: &Uri) -> Result<Uri> {
    let host = proxy
        .host()
        .filter(|h| !h.is_empty())
        .context("SOCKS5 proxy URL is missing a host")?;
    let port = parse_explicit_port(proxy)?.unwrap_or(SOCKS5_DEFAULT_PORT);
    // `http::Uri::host()` keeps brackets on IPv6 literals (e.g. `[::1]`).
    // Explicit `:1080` prevents `hyper-util`'s `HttpConnector` from defaulting
    // non-https schemes to port 80, and userinfo is stripped because
    // credentials are supplied separately via `SocksV5::with_auth`.
    let authority = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let scheme = proxy.scheme_str().unwrap_or("socks5").to_ascii_lowercase();
    format!("{scheme}://{authority}")
        .parse::<Uri>()
        .context("building normalized SOCKS5 proxy URL")
}

pub(crate) fn socks5_credentials(proxy: &Uri) -> Result<Option<(String, String)>> {
    if let Some(authority) = proxy.authority()
        && let Some((userinfo, _)) = authority.as_str().split_once('@')
    {
        let (raw_user, raw_pass) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let user = percent_decode_str(raw_user)
            .decode_utf8()
            .context("SOCKS5 proxy username is not valid UTF-8")?
            .into_owned();
        let pass = percent_decode_str(raw_pass)
            .decode_utf8()
            .context("SOCKS5 proxy password is not valid UTF-8")?
            .into_owned();
        ensure!(
            user.len() <= 255 && pass.len() <= 255,
            "SOCKS5 proxy credentials exceed 255-byte RFC 1929 limit"
        );
        return Ok(Some((user, pass)));
    }
    Ok(None)
}

pub(crate) fn socks5_with_auth<C>(proxy: &Uri, connector: SocksV5<C>) -> Result<SocksV5<C>> {
    if let Some((user, pass)) = socks5_credentials(proxy)? {
        return Ok(connector.with_auth(user, pass));
    }
    Ok(connector)
}

fn select_env_proxy(
    server: &Uri,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<String>, String> {
    let exclusions = first_nonempty(env("NO_PROXY"), env("no_proxy"));
    if let Ok(Some(value)) = &exclusions
        && matches(server, value)
    {
        return Ok(None);
    }

    let names: &[&str] = match server.scheme_str() {
        Some(scheme) if scheme.eq_ignore_ascii_case("http") => {
            &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        }
        _ => &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"],
    };
    for name in names {
        let Some(raw) = env(name) else {
            continue;
        };
        let value = raw
            .into_string()
            .map_err(|_| "invalid proxy URL in environment".to_string())?;
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            exclusions?;
            return Ok(Some(trimmed.to_owned()));
        }
    }
    Ok(None)
}

fn resolve_proxy(
    server: &Uri,
    explicit_proxy: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<Uri>, KubeconfigError> {
    if let Some(url) = explicit_proxy.map(str::trim).filter(|url| !url.is_empty()) {
        return url
            .parse::<Uri>()
            .map(Some)
            .map_err(KubeconfigError::ParseProxyUrl);
    }

    Ok(
        select_env_proxy(server, |name| env(name).map(OsString::from))
            .ok()
            .flatten()
            .and_then(|proxy| proxy.parse::<Uri>().ok()),
    )
}

fn first_nonempty(
    upper: Option<OsString>,
    lower: Option<OsString>,
) -> Result<Option<String>, String> {
    let decode = |raw: OsString| {
        raw.into_string()
            .map_err(|_| "invalid NO_PROXY setting in environment".to_string())
    };
    if let Some(raw) = upper {
        let value = decode(raw)?;
        if !value.trim().is_empty() {
            return Ok(Some(value));
        }
    }
    if let Some(raw) = lower {
        let value = decode(raw)?;
        if !value.trim().is_empty() {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn matches(server: &Uri, exclusions: &str) -> bool {
    let Some(host) = server.host() else {
        return false;
    };
    let raw_host = host.trim_start_matches('[').trim_end_matches(']');
    let address = raw_host.parse::<IpAddr>().ok();
    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if address.is_none() && host.is_empty() {
        return false;
    }
    let port = server.port_u16().or_else(|| match server.scheme_str() {
        Some("http") => Some(80),
        Some("https") => Some(443),
        _ => None,
    });
    exclusions
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            if entry == "*" {
                return true;
            }
            if let Ok(network) = entry.parse::<ipnet::IpNet>() {
                return address.is_some_and(|address| network.contains(&address));
            }
            if let Ok(ip) = entry.parse::<IpAddr>() {
                return address == Some(ip);
            }
            let (entry_host, entry_port) = if let Some(rest) = entry.strip_prefix('[') {
                let Some((host, suffix)) = rest.split_once(']') else {
                    return false;
                };
                if suffix.is_empty() {
                    (host, None)
                } else if let Some(port) = suffix.strip_prefix(':') {
                    (host, Some(port))
                } else {
                    return false;
                }
            } else if let Some((host, port)) = entry.split_once(':') {
                (host, Some(port))
            } else {
                (entry, None)
            };
            if let Some(entry_port) = entry_port
                && (entry_port.is_empty() || entry_port.parse::<u16>().ok() != port)
            {
                return false;
            }
            if let Ok(ip) = entry_host.parse::<IpAddr>() {
                return address == Some(ip);
            }
            if address.is_some() {
                return false;
            }
            let entry_host = entry_host.to_ascii_lowercase();
            let leading_dot = entry_host.starts_with('.') || entry_host.starts_with("*.");
            let domain = entry_host
                .strip_prefix("*.")
                .or_else(|| entry_host.strip_prefix('.'))
                .unwrap_or(&entry_host)
                .trim_end_matches('.');
            if domain.is_empty() {
                return false;
            }
            if leading_dot {
                host.strip_suffix(domain)
                    .is_some_and(|prefix| prefix.ends_with('.'))
            } else {
                host == domain
                    || host
                        .strip_suffix(domain)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn exclusions_match_hosts_addresses_networks_ports_and_trailing_dots() {
        for (server, exclusions, expected) in [
            ("https://rke2-server:6443", "rke2-server", true),
            ("https://rke2-server:6443", " other, RKE2-SERVER , ", true),
            ("https://rke2-server:6443", "other", false),
            ("https://rke2-server:6443", "", false),
            ("https://rke2-server:6443", " , , ", false),
            ("https://api.example.com:6443", "example.com", true),
            ("https://example.com", "example.com", true),
            ("https://notexample.com", "example.com", false),
            ("https://example.com.evil", "example.com", false),
            ("https://api.example.com", ".example.com", true),
            ("https://example.com", ".example.com", false),
            ("https://api.example.com", "*.example.com", true),
            ("https://example.com", "*.example.com", false),
            ("https://api.example.com", "*example.com", false),
            ("https://api.example.com.:6443", "example.com", true),
            ("https://api.example.com:6443", "example.com.", true),
            ("https://example.com.:6443", "example.com.", true),
            ("https://api.example.com.:6443", ".example.com.", true),
            ("https://example.com.:6443", ".example.com.", false),
            ("https://api.example.com.:6443", "*.example.com.", true),
            ("https://example.com.:6443", "*.example.com.", false),
            (
                "https://api.example.com.:6443",
                "api.example.com.:6443",
                true,
            ),
            ("https://api.example.com:6443", ".", false),
            ("https://api.example.com:6443", "*.", false),
            ("https://api.example.com:6443", "..", false),
            ("https://notexample.com.", "example.com.", false),
            ("https://rke2-server:6443", "rke2-server:6443", true),
            ("https://rke2-server:6443", "rke2-server:443", false),
            ("https://rke2-server", "rke2-server:443", true),
            ("http://rke2-server", "rke2-server:80", true),
            ("https://rke2-server", "rke2-server:", false),
            ("https://rke2-server", "rke2-server:invalid", false),
            ("https://10.20.30.40:6443", "10.20.30.40", true),
            ("https://10.20.30.40:6443", "10.20.30.40:6443", true),
            ("https://10.20.30.40:6443", "10.20.30.40:443", false),
            ("https://10.20.30.40", "10.20.0.0/16", true),
            ("https://10.21.30.40", "10.20.0.0/16", false),
            ("https://10.20.30.40", "10.20.0.0/99", false),
            ("https://10.20.30.40", "30.40", false),
            ("https://rke2-server", "10.20.0.0/16", false),
            ("https://[2001:db8::1]:6443", "2001:db8::1", true),
            ("https://[2001:db8::1]:6443", "[2001:db8::1]", true),
            ("https://[2001:db8::1]:6443", "[2001:db8::1]:6443", true),
            ("https://[2001:db8::1]:6443", "[2001:db8::1]:443", false),
            ("https://[2001:db8::1]", "2001:db8::/32", true),
            ("https://[2001:db9::1]", "2001:db8::/32", false),
            ("https://[2001:db8::1]", "[2001:db8::1", false),
            ("https://[2001:db8::1]", "[2001:db8::1]invalid", false),
            ("https://rke2-server", "*", true),
            ("https://10.20.30.40", "*", true),
            ("https://[2001:db8::1]", "*", true),
            ("https://rke2-server", "https://rke2-server", false),
        ] {
            assert_eq!(
                matches(&server.parse().unwrap(), exclusions),
                expected,
                "{server}, {exclusions}"
            );
        }
    }

    #[test]
    fn resolve_proxy_supports_http_https_all_proxy_and_explicit_override() {
        let env_map = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        };

        let env = env_map(&[
            ("HTTP_PROXY", "http://http-proxy:8080"),
            ("HTTPS_PROXY", "http://https-proxy:8443"),
        ]);
        let got = resolve_proxy(&"http://api.local:8080".parse().unwrap(), None, |k| {
            env.get(k).cloned()
        })
        .unwrap();
        assert_eq!(got.unwrap().to_string(), "http://http-proxy:8080/");

        let got = resolve_proxy(&"https://api.local:6443".parse().unwrap(), None, |k| {
            env.get(k).cloned()
        })
        .unwrap();
        assert_eq!(got.unwrap().to_string(), "http://https-proxy:8443/");

        let env = env_map(&[("ALL_PROXY", "socks5h://user:pass@socks.local:1080")]);
        for server in ["http://api.local:8080", "https://api.local:6443"] {
            let got =
                resolve_proxy(&server.parse().unwrap(), None, |k| env.get(k).cloned()).unwrap();
            assert_eq!(
                got.unwrap().to_string(),
                "socks5h://user:pass@socks.local:1080/"
            );
        }

        let env = env_map(&[("ALL_PROXY", ""), ("all_proxy", "http://fallback:3128")]);
        let got = resolve_proxy(&"https://api.local:6443".parse().unwrap(), None, |k| {
            env.get(k).cloned()
        })
        .unwrap();
        assert_eq!(got.unwrap().to_string(), "http://fallback:3128/");

        let env = env_map(&[
            ("ALL_PROXY", "http://fallback:3128"),
            ("NO_PROXY", "api.local.,"),
        ]);
        let got = resolve_proxy(&"https://api.local:6443".parse().unwrap(), None, |k| {
            env.get(k).cloned()
        })
        .unwrap();
        assert!(got.is_none());

        let env = env_map(&[("HTTPS_PROXY", "http://env:8080"), ("NO_PROXY", "*")]);
        let got = resolve_proxy(
            &"https://api.local:6443".parse().unwrap(),
            Some("http://explicit:9090"),
            |k| env.get(k).cloned(),
        )
        .unwrap();
        assert_eq!(got.unwrap().to_string(), "http://explicit:9090/");

        for var in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
            let env = env_map(&[(var, "http://[bad proxy")]);
            let server = if var == "HTTP_PROXY" {
                "http://api.local:8080"
            } else {
                "https://api.local:6443"
            };
            let got = resolve_proxy(&server.parse().unwrap(), None, |k| env.get(k).cloned())
                .expect("malformed env proxy must be ignored");
            assert!(got.is_none(), "{var}");
        }

        let err = resolve_proxy(
            &"https://api.local:6443".parse().unwrap(),
            Some("http://[bad proxy"),
            |_| None,
        );
        assert!(matches!(err, Err(KubeconfigError::ParseProxyUrl(_))));
    }

    #[test]
    fn check_env_warns_on_unrecognized_entries_without_mutating_env() {
        let env_map = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        };

        let env = env_map(&[("NO_PROXY", "localhost,127.0.0.1,")]);
        assert!(check_env_with(|k| env.get(k).cloned()).is_empty());

        let env = env_map(&[("NO_PROXY", "<local>,localhost,a b")]);
        assert_eq!(
            check_env_with(|k| env.get(k).cloned()),
            vec!["NO_PROXY: ignoring 2 entries that are not a host, IP address or CIDR range"]
        );

        let env = env_map(&[("NO_PROXY", "localhost"), ("no_proxy", "<local>")]);
        assert!(check_env_with(|k| env.get(k).cloned()).is_empty());

        let env = env_map(&[("NO_PROXY", "  "), ("no_proxy", "<local>")]);
        assert_eq!(
            check_env_with(|k| env.get(k).cloned()),
            vec!["no_proxy: ignoring 1 entry that is not a host, IP address or CIDR range"]
        );
    }

    #[test]
    fn dropped_warning_counts_entries_without_quoting_them() {
        assert_eq!(
            dropped_warning("NO_PROXY", 1),
            "NO_PROXY: ignoring 1 entry that is not a host, IP address or CIDR range"
        );
        assert_eq!(
            dropped_warning("no_proxy", 3),
            "no_proxy: ignoring 3 entries that are not a host, IP address or CIDR range"
        );
    }

    #[test]
    fn uppercase_exclusions_take_priority_unless_empty() {
        for (upper, lower, expected) in [
            (Some("upper"), Some("lower"), Some("upper")),
            (Some(""), Some("lower"), Some("lower")),
            (Some(" \t\n"), Some("lower"), Some("lower")),
            (Some(" upper "), Some("lower"), Some(" upper ")),
            (None, Some("lower"), Some("lower")),
            (Some("upper"), None, Some("upper")),
            (None, None, None),
            (Some(""), Some(""), None),
            (Some(" \t"), Some("\n "), None),
            (None, Some(" \t\n"), None),
        ] {
            assert_eq!(
                first_nonempty(upper.map(OsString::from), lower.map(OsString::from))
                    .unwrap()
                    .as_deref(),
                expected
            );
        }
    }

    #[test]
    fn strip_userinfo_and_basic_auth_decode_credentials() {
        for (raw, want_uri, want_auth) in [
            (
                "http://alice:pa%40ss%3Aword@127.0.0.1:8070/",
                "http://127.0.0.1:8070/",
                Some(format!("Basic {}", STANDARD.encode("alice:pa@ss:word"))),
            ),
            (
                "http://alice@127.0.0.1:8070/",
                "http://127.0.0.1:8070/",
                Some(format!("Basic {}", STANDARD.encode("alice:"))),
            ),
            (
                "HTTPS://user:secret@[::1]:8443",
                "https://[::1]:8443/",
                Some(format!("Basic {}", STANDARD.encode("user:secret"))),
            ),
            (
                "http://proxy.example.com",
                "http://proxy.example.com/",
                None,
            ),
            ("https://[::1]", "https://[::1]/", None),
        ] {
            let uri: Uri = raw.parse().unwrap();
            assert_eq!(strip_userinfo(&uri).unwrap().to_string(), want_uri, "{raw}");
            let header = basic_auth_header(&uri).unwrap();
            assert_eq!(
                header.as_ref().map(|h| h.to_str().unwrap().to_owned()),
                want_auth,
                "{raw}"
            );
            if let Some(h) = header {
                assert!(h.is_sensitive(), "{raw}");
            }
        }

        assert!(strip_userinfo(&Uri::from_static("/no-host")).is_err());

        for bad in [
            "http://proxy.example:99999",
            "http://alice:secret@proxy.example:99999",
            "https://[::1]:99999",
            "http://proxy.example:",
            "socks5://proxy.example:99999",
            "socks5h://[::1]:99999",
            "socks5://proxy.example:",
        ] {
            let uri: Uri = bad.parse().unwrap();
            assert!(strip_userinfo(&uri).is_err(), "strip_userinfo({bad})");
            assert!(
                normalize_socks5_proxy(&uri).is_err(),
                "normalize_socks5_proxy({bad})"
            );
        }
    }

    #[test]
    fn resolve_env_rejects_malformed_proxy_without_echoing_it() {
        let target: Uri = "https://loki.example.com".parse().unwrap();
        let err = resolve_env_with(&target, |k| {
            (k == "HTTPS_PROXY").then(|| OsString::from("http://alice:secret@[bad proxy"))
        })
        .unwrap_err();
        assert!(err.contains("invalid proxy URL"), "{err}");
        assert!(!err.contains("alice"), "{err}");
        assert!(!err.contains("secret"), "{err}");

        let bypassed = resolve_env_with(&target, |k| match k {
            "HTTPS_PROXY" => Some(OsString::from("http://[bad proxy")),
            "NO_PROXY" => Some(OsString::from("loki.example.com")),
            _ => None,
        })
        .unwrap();
        assert!(bypassed.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_env_rejects_non_unicode_proxy_and_non_unicode_no_proxy_when_proxied() {
        use std::os::unix::ffi::OsStringExt;

        let target: Uri = "https://loki.example.com".parse().unwrap();
        let non_utf8 = || OsString::from_vec(vec![0xff, 0xfe]);

        let err = resolve_env_with(&target, |k| (k == "HTTPS_PROXY").then(non_utf8)).unwrap_err();
        assert!(err.contains("invalid proxy URL"), "{err}");

        let bypassed = resolve_env_with(&target, |k| match k {
            "HTTPS_PROXY" => Some(non_utf8()),
            "NO_PROXY" => Some(OsString::from("loki.example.com")),
            _ => None,
        })
        .unwrap();
        assert!(bypassed.is_none());

        let err = resolve_env_with(&target, |k| match k {
            "HTTPS_PROXY" => Some(OsString::from("http://proxy.example:8080")),
            "NO_PROXY" => Some(non_utf8()),
            "no_proxy" => Some(OsString::from("*")),
            _ => None,
        })
        .unwrap_err();
        assert!(err.contains("invalid NO_PROXY"), "{err}");

        let err = resolve_env_with(&target, |k| match k {
            "HTTPS_PROXY" => Some(OsString::from("http://proxy.example:8080")),
            "NO_PROXY" => Some(OsString::from("  ")),
            "no_proxy" => Some(non_utf8()),
            _ => None,
        })
        .unwrap_err();
        assert!(err.contains("invalid NO_PROXY"), "{err}");

        let direct = resolve_env_with(&target, |k| match k {
            "NO_PROXY" => Some(non_utf8()),
            _ => None,
        })
        .unwrap();
        assert!(direct.is_none());
    }
}
