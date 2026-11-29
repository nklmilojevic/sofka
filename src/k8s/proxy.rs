use std::net::IpAddr;

use http::Uri;
use kube::{Config, config::KubeconfigError};

/// Inspect `NO_PROXY` / `no_proxy` without mutating the process environment
/// and return a warning for each active variable that contains non-empty
/// entries we cannot match as a host, IP address, or CIDR range.
///
/// Empty entries (such as a trailing comma) are silently ignored when matching
/// and do not warn.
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
        // A non-blank NO_PROXY hides no_proxy, so do not also warn about an
        // inactive lowercase value.
        if name == "NO_PROXY" && !value.trim().is_empty() {
            break;
        }
    }
    warnings
}

/// Names the variable and counts the entries, but never quotes them: the
/// environment can hold values that should not reach stderr or a log.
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

/// Resolve and install `config.proxy_url` from an explicit kubeconfig
/// `proxy-url` or the process proxy environment variables (`HTTPS_PROXY`,
/// `HTTP_PROXY`, `ALL_PROXY`, and their lowercase counterparts), honoring
/// `NO_PROXY` / `no_proxy` for environment-derived proxies.
pub(super) fn apply(
    config: &mut Config,
    explicit_proxy: Option<&str>,
) -> Result<(), KubeconfigError> {
    config.proxy_url = resolve_proxy(&config.cluster_url, explicit_proxy, |name| {
        std::env::var(name).ok()
    })?;
    Ok(())
}

fn resolve_proxy(
    server: &Uri,
    explicit_proxy: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<Uri>, KubeconfigError> {
    // An explicit kubeconfig proxy takes priority over environment exclusions.
    if let Some(url) = explicit_proxy.map(str::trim).filter(|url| !url.is_empty()) {
        return url
            .parse::<Uri>()
            .map(Some)
            .map_err(KubeconfigError::ParseProxyUrl);
    }

    let env_nonempty = |name: &str| {
        env(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let proxy = match server.scheme_str() {
        Some("http") => env_nonempty("HTTP_PROXY").or_else(|| env_nonempty("http_proxy")),
        _ => env_nonempty("HTTPS_PROXY").or_else(|| env_nonempty("https_proxy")),
    }
    .or_else(|| env_nonempty("ALL_PROXY"))
    .or_else(|| env_nonempty("all_proxy"));

    let Some(proxy) = proxy else {
        return Ok(None);
    };

    let exclusions = first_nonempty(env("NO_PROXY"), env("no_proxy"));
    if exclusions.is_some_and(|value| matches(server, &value)) {
        return Ok(None);
    }

    // Ignore unparsable environment proxies to match kube-rs behavior; explicit
    // kubeconfig proxy-url entries still fail fast above.
    Ok(proxy.parse::<Uri>().ok())
}

fn first_nonempty(upper: Option<String>, lower: Option<String>) -> Option<String> {
    upper
        .filter(|value| !value.trim().is_empty())
        .or(lower.filter(|value| !value.trim().is_empty()))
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
            // Trailing DNS dots on server host or NO_PROXY entries.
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

        // HTTP cluster uses HTTP_PROXY, ignoring HTTPS_PROXY.
        let env = env_map(&[
            ("HTTP_PROXY", "http://http-proxy:8080"),
            ("HTTPS_PROXY", "http://https-proxy:8443"),
        ]);
        let got = resolve_proxy(&"http://api.local:8080".parse().unwrap(), None, |k| {
            env.get(k).cloned()
        })
        .unwrap();
        assert_eq!(got.unwrap().to_string(), "http://http-proxy:8080/");

        // HTTPS cluster uses HTTPS_PROXY, ignoring HTTP_PROXY.
        let got = resolve_proxy(&"https://api.local:6443".parse().unwrap(), None, |k| {
            env.get(k).cloned()
        })
        .unwrap();
        assert_eq!(got.unwrap().to_string(), "http://https-proxy:8443/");

        // ALL_PROXY / all_proxy acts as fallback for both HTTP and HTTPS.
        let env = env_map(&[("ALL_PROXY", "socks5h://user:pass@socks.local:1080")]);
        for server in ["http://api.local:8080", "https://api.local:6443"] {
            let got =
                resolve_proxy(&server.parse().unwrap(), None, |k| env.get(k).cloned()).unwrap();
            assert_eq!(
                got.unwrap().to_string(),
                "socks5h://user:pass@socks.local:1080/"
            );
        }

        // Lowercase all_proxy fallback when uppercase is empty.
        let env = env_map(&[("ALL_PROXY", ""), ("all_proxy", "http://fallback:3128")]);
        let got = resolve_proxy(&"https://api.local:6443".parse().unwrap(), None, |k| {
            env.get(k).cloned()
        })
        .unwrap();
        assert_eq!(got.unwrap().to_string(), "http://fallback:3128/");

        // NO_PROXY with trailing dot suppresses ALL_PROXY.
        let env = env_map(&[
            ("ALL_PROXY", "http://fallback:3128"),
            ("NO_PROXY", "api.local.,"),
        ]);
        let got = resolve_proxy(&"https://api.local:6443".parse().unwrap(), None, |k| {
            env.get(k).cloned()
        })
        .unwrap();
        assert!(got.is_none());

        // Explicit kubeconfig proxy-url overrides both env proxies and NO_PROXY=*.
        let env = env_map(&[("HTTPS_PROXY", "http://env:8080"), ("NO_PROXY", "*")]);
        let got = resolve_proxy(
            &"https://api.local:6443".parse().unwrap(),
            Some("http://explicit:9090"),
            |k| env.get(k).cloned(),
        )
        .unwrap();
        assert_eq!(got.unwrap().to_string(), "http://explicit:9090/");

        // Malformed env-derived proxies are ignored rather than aborting config loading.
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

        // Malformed explicit kubeconfig proxy-url still returns an error.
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

        // Empty entries and trailing commas do not warn.
        let env = env_map(&[("NO_PROXY", "localhost,127.0.0.1,")]);
        assert!(check_env_with(|k| env.get(k).cloned()).is_empty());

        // Unrecognized non-empty entries warn with count only, never quoting values.
        let env = env_map(&[("NO_PROXY", "<local>,localhost,a b")]);
        assert_eq!(
            check_env_with(|k| env.get(k).cloned()),
            vec!["NO_PROXY: ignoring 2 entries that are not a host, IP address or CIDR range"]
        );

        // Non-blank NO_PROXY hides no_proxy so no_proxy does not emit a second warning.
        let env = env_map(&[("NO_PROXY", "localhost"), ("no_proxy", "<local>")]);
        assert!(check_env_with(|k| env.get(k).cloned()).is_empty());

        // Blank NO_PROXY falls through to no_proxy.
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
                first_nonempty(upper.map(str::to_owned), lower.map(str::to_owned)).as_deref(),
                expected
            );
        }
    }
}
