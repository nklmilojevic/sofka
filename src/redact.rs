use std::borrow::Cow;
use std::net::{IpAddr, SocketAddr};
use std::sync::OnceLock;

use aho_corasick::AhoCorasick;

pub const REDACTED: &str = "«redacted»";

pub const CREDENTIAL_HINTS: &[&str] = &[
    "token",
    "password",
    "passwd",
    "passphrase",
    "secret",
    "apikey",
    "api-key",
    "api_key",
    "credential",
    "private-key",
    "private_key",
    "privatekey",
    "authorization",
    "client-key-data",
    "client_key",
    "client-certificate-data",
    "certificate-authority-data",
    "cookie",
];

const SPECIALS: &[&str] = &["bearer", "basic", "eyj", "://", "-----begin "];

const TERMINATORS: &[u8] = b" \t\r\n,;&\"'}])";

const SCHEMES: &[&str] = &["bearer", "basic", "negotiate", "digest"];

const PEM_BEGIN: &[u8] = b"-----begin ";
const PEM_END: &[u8] = b"-----end ";
const PEM_DASHES: &[u8] = b"-----";

enum MatchKind {
    CredentialHint,
    Special(&'static str),
}

fn classify_match(idx: usize) -> MatchKind {
    match idx.checked_sub(CREDENTIAL_HINTS.len()) {
        None => MatchKind::CredentialHint,
        Some(special) => MatchKind::Special(SPECIALS[special]),
    }
}

fn matcher() -> &'static AhoCorasick {
    static MATCHER: OnceLock<AhoCorasick> = OnceLock::new();
    MATCHER.get_or_init(|| {
        let patterns: Vec<&str> = CREDENTIAL_HINTS.iter().chain(SPECIALS).copied().collect();
        AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .match_kind(aho_corasick::MatchKind::LeftmostLongest)
            .build(patterns)
            .expect("static redaction patterns")
    })
}

pub fn is_credential_key(key: &str) -> bool {
    matcher().find_iter(key).any(|m| {
        matches!(
            classify_match(m.pattern().as_usize()),
            MatchKind::CredentialHint
        )
    })
}

pub fn text(input: &str) -> Cow<'_, str> {
    match credentials(input) {
        Cow::Borrowed(value) => ip_addresses(value),
        Cow::Owned(value) => match ip_addresses(&value) {
            Cow::Owned(masked) => Cow::Owned(masked),
            Cow::Borrowed(_) => Cow::Owned(value),
        },
    }
}

fn ip_addresses(input: &str) -> Cow<'_, str> {
    static CANDIDATES: OnceLock<regex::Regex> = OnceLock::new();
    let candidates = CANDIDATES
        .get_or_init(|| regex::Regex::new(r"[0-9A-Fa-f:.]+").expect("static IP address pattern"));
    let mut out: Option<String> = None;
    let mut last = 0;
    for candidate in candidates.find_iter(input) {
        let attached_right = input[candidate.end()..]
            .chars()
            .next()
            .is_some_and(ip_name_char);
        let raw = if attached_right {
            let Some(trimmed) = trim_attached_right(candidate.as_str()) else {
                continue;
            };
            trimmed
        } else {
            let trimmed = candidate.as_str().trim_end_matches('.');
            if trimmed.ends_with(':') && !trimmed.ends_with("::") {
                &trimmed[..trimmed.len() - 1]
            } else {
                trimmed
            }
        };
        let Some((offset, length)) =
            find_ip_in_candidate(input, candidate.start(), raw).or_else(|| {
                (!attached_right)
                    .then(|| trim_trailing_hex_label(raw))
                    .flatten()
                    .and_then(|trimmed| find_ip_in_candidate(input, candidate.start(), trimmed))
            })
        else {
            continue;
        };
        let start = candidate.start() + offset;
        let end = start + length;
        let output = out.get_or_insert_with(|| String::with_capacity(input.len()));
        output.push_str(&input[last..start]);
        output.push_str(REDACTED);
        last = end;
    }
    match out {
        Some(mut output) => {
            output.push_str(&input[last..]);
            Cow::Owned(output)
        }
        None => Cow::Borrowed(input),
    }
}

fn trim_attached_right(cand: &str) -> Option<&str> {
    let colon = cand.rfind(':')?;
    let prefix = &cand[..colon];
    if (prefix.ends_with(':') && !prefix.ends_with("::")) || cand[colon..].starts_with("::") {
        return None;
    }
    Some(prefix)
}

fn trim_trailing_hex_label(raw: &str) -> Option<&str> {
    let colon = raw.rfind(':')?;
    let prefix = &raw[..colon];
    let suffix = &raw[colon + 1..];
    if (prefix.ends_with(':') && !prefix.ends_with("::"))
        || suffix.is_empty()
        || !suffix.bytes().any(|b| b.is_ascii_alphabetic())
    {
        return None;
    }
    Some(prefix)
}

fn find_ip_in_candidate(input: &str, cand_start: usize, raw: &str) -> Option<(usize, usize)> {
    let attached_left = input[..cand_start]
        .chars()
        .next_back()
        .is_some_and(ip_name_char);
    let mut offset = 0;

    if attached_left {
        let colon = raw.find(':')?;
        if raw[colon..].starts_with("::") && !raw[colon..].starts_with(":::") {
            return None;
        }
        offset = colon + 1;
    } else if raw.starts_with(':') && !raw.starts_with("::") {
        offset = 1;
    }

    if let Some(len) = parse_ip_len(&raw[offset..]) {
        return Some((offset, len));
    }

    while let Some(rel_colon) = raw[offset..].find(':') {
        let seg = &raw[offset..offset + rel_colon];
        let after_colon = &raw[offset + rel_colon..];
        if after_colon.starts_with("::") && !after_colon.starts_with(":::") {
            break;
        }
        offset += rel_colon + 1;
        if let Some(len) = parse_ip_len(&raw[offset..]) {
            let matched = &raw[offset..offset + len];
            if matched.contains('.')
                || seg.is_empty()
                || seg.len() > 4
                || seg.bytes().any(|b| b.is_ascii_alphabetic())
            {
                return Some((offset, len));
            }
        }
    }
    None
}

fn parse_ip_len(value: &str) -> Option<usize> {
    if value.parse::<IpAddr>().is_ok() {
        Some(value.len())
    } else if value.parse::<SocketAddr>().is_ok() {
        Some(value.rfind(':').expect("socket address has a port"))
    } else {
        None
    }
}

fn ip_name_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.')
}

pub fn credentials(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out: Option<String> = None;
    let mut last = 0usize;

    for m in matcher().find_iter(input) {
        if m.start() < last {
            continue;
        }
        let span = match classify_match(m.pattern().as_usize()) {
            MatchKind::CredentialHint => key_value_span(input, m.start(), m.end()),
            MatchKind::Special("://") => userinfo_span(bytes, m.end()),
            MatchKind::Special("eyj") => jwt_span(input, m.start()),
            MatchKind::Special("-----begin ") => pem_private_key_span(bytes, m.start()),
            MatchKind::Special(_) => standalone_scheme_span(input, m.start(), m.end()),
        };
        let Some((start, end)) = span else { continue };
        let out = out.get_or_insert_with(|| String::with_capacity(input.len()));
        out.push_str(&input[last..start]);
        out.push_str(REDACTED);
        last = end;
    }

    match out {
        Some(mut out) => {
            out.push_str(&input[last..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(input),
    }
}

pub(crate) fn is_credential_cli_flag(flag: &str) -> bool {
    let Some(rest) = flag.strip_prefix("--") else {
        return false;
    };
    if rest.is_empty()
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || !is_credential_key(rest)
    {
        return false;
    }
    let lower = rest.to_ascii_lowercase();
    !matches!(
        lower.split(['-', '_']).next(),
        Some(
            "enable"
                | "disable"
                | "no"
                | "use"
                | "with"
                | "without"
                | "allow"
                | "skip"
                | "force"
                | "require"
        )
    )
}

fn key_value_span(input: &str, key_start: usize, after_key: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    let mut i = after_key;
    while bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'))
    {
        i += 1;
    }
    let key_end = i;
    let mut saw_quote = false;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                saw_quote = true;
                i += 1;
            }
            b'\\' if matches!(bytes.get(i + 1), Some(b'"' | b'\'')) => {
                saw_quote = true;
                i += 2;
            }
            _ => break,
        }
    }
    let mut saw_space = false;
    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        saw_space = true;
        i += 1;
    }
    if let Some(&sep @ (b'=' | b':')) = bytes.get(i) {
        i += 1;
        while matches!(bytes.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        return value_span(bytes, key_start, i, sep == b':', false);
    }
    if !saw_quote && saw_space && cli_flag_at(input, key_start, key_end) {
        return value_span(bytes, key_start, i, false, true);
    }
    None
}

fn cli_flag_at(input: &str, key_start: usize, key_end: usize) -> bool {
    let bytes = input.as_bytes();
    let mut flag_start = key_start;
    while flag_start > 0
        && (bytes[flag_start - 1].is_ascii_alphanumeric()
            || matches!(bytes[flag_start - 1], b'_' | b'-'))
    {
        flag_start -= 1;
    }
    let clean_before = flag_start == 0
        || matches!(
            bytes[flag_start - 1],
            b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'[' | b'(' | b';' | b',' | b'='
        );
    clean_before && is_credential_cli_flag(&input[flag_start..key_end])
}

fn value_span(
    bytes: &[u8],
    key_start: usize,
    i: usize,
    is_yaml_colon: bool,
    reject_leading_dash: bool,
) -> Option<(usize, usize)> {
    if bytes.get(i) == Some(&b'\\')
        && let Some(&q @ (b'"' | b'\'')) = bytes.get(i + 1)
    {
        return escaped_quoted_value_span(bytes, i + 2, q);
    }
    match bytes.get(i) {
        Some(&q @ (b'"' | b'\'')) => quoted_value_span(bytes, i + 1, q),
        Some(&b) => {
            if is_yaml_colon && matches!(b, b'|' | b'>') {
                match yaml_block_scalar_span(bytes, key_start, i) {
                    BlockScalar::Span(start, end) => return Some((start, end)),
                    BlockScalar::Empty => return None,
                    BlockScalar::NotBlock => {}
                }
            }
            if reject_leading_dash && (b == b'-' || TERMINATORS.contains(&b)) {
                return None;
            }
            if let Some(span) = pem_private_key_span(bytes, i) {
                return Some(span);
            }
            if let Some(span) = scheme_here(bytes, i) {
                return Some(span);
            }
            let end = bytes[i..]
                .iter()
                .position(|b| TERMINATORS.contains(b))
                .map_or(bytes.len(), |n| i + n);
            (end > i).then_some((i, end))
        }
        None => None,
    }
}

fn quoted_value_span(bytes: &[u8], start: usize, q: u8) -> Option<(usize, usize)> {
    let mut end = start;
    while end < bytes.len() {
        match bytes[end] {
            b'\\' if bytes.get(end + 1).is_some_and(u8::is_ascii) => end += 2,
            c if c == q => break,
            _ => end += 1,
        }
    }
    (end > start).then_some((start, end))
}

fn escaped_quoted_value_span(bytes: &[u8], start: usize, q: u8) -> Option<(usize, usize)> {
    let mut end = start;
    while end < bytes.len() {
        match bytes[end] {
            c if c == q => break,
            b'\\' => {
                if bytes.get(end + 1) == Some(&q) {
                    break;
                }
                if bytes.get(end + 1) == Some(&b'\\') {
                    if bytes.get(end + 2) == Some(&b'\\')
                        && matches!(bytes.get(end + 3), Some(&c) if c == q || c == b'\\')
                    {
                        end += 4;
                    } else {
                        end += 2;
                    }
                } else if bytes.get(end + 1).is_some_and(u8::is_ascii) {
                    end += 2;
                } else {
                    end += 1;
                }
            }
            _ => end += 1,
        }
    }
    (end > start).then_some((start, end))
}

enum BlockScalar {
    NotBlock,
    Empty,
    Span(usize, usize),
}

fn yaml_block_scalar_span(bytes: &[u8], key_start: usize, scalar_pos: usize) -> BlockScalar {
    let mut p = scalar_pos + 1;
    let mut saw_chomp = false;
    let mut explicit_indent: Option<usize> = None;
    while let Some(&b) = bytes.get(p) {
        match b {
            b'-' | b'+' if !saw_chomp => {
                saw_chomp = true;
                p += 1;
            }
            b'1'..=b'9' if explicit_indent.is_none() => {
                explicit_indent = Some((b - b'0') as usize);
                p += 1;
            }
            _ => break,
        }
    }
    while matches!(bytes.get(p), Some(b' ' | b'\t')) {
        p += 1;
    }
    if bytes.get(p) == Some(&b'#') {
        p = line_end(bytes, p);
    }
    let mut pos = match bytes.get(p) {
        Some(b'\n') => p + 1,
        Some(b'\r') if bytes.get(p + 1) == Some(&b'\n') => p + 2,
        Some(b'\r') => p + 1,
        _ => return BlockScalar::NotBlock,
    };

    let key_line_start = bytes[..key_start]
        .iter()
        .rposition(|&b| b == b'\n' || b == b'\r')
        .map_or(0, |n| n + 1);
    let key_indent = bytes[key_line_start..key_start]
        .iter()
        .take_while(|&&b| b == b' ')
        .count();

    let mut content_indent = explicit_indent.map(|n| key_indent + n);
    let mut content_start: Option<usize> = None;
    let mut content_end = 0;

    while pos < bytes.len() {
        let le = line_end(bytes, pos);
        let line = &bytes[pos..le];
        let indent = line.iter().take_while(|&&b| b == b' ').count();
        let blank = line.iter().all(|b| matches!(b, b' ' | b'\t'));
        if !blank {
            match content_indent {
                None => {
                    if indent <= key_indent {
                        break;
                    }
                    content_indent = Some(indent);
                    content_start = Some(pos + indent);
                    content_end = le;
                }
                Some(ci) => {
                    if indent < ci {
                        break;
                    }
                    if content_start.is_none() {
                        content_start = Some(pos + ci);
                    }
                    content_end = le;
                }
            }
        }
        pos = match bytes.get(le) {
            Some(b'\r') if bytes.get(le + 1) == Some(&b'\n') => le + 2,
            Some(b'\r' | b'\n') => le + 1,
            _ => bytes.len(),
        };
    }

    match content_start {
        Some(start) => BlockScalar::Span(start, content_end),
        None => BlockScalar::Empty,
    }
}

fn pem_private_key_span(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let rest = bytes.get(at..)?;
    if rest.len() < PEM_BEGIN.len() || !rest[..PEM_BEGIN.len()].eq_ignore_ascii_case(PEM_BEGIN) {
        return None;
    }
    let label_start = at + PEM_BEGIN.len();
    let header_limit = line_end(bytes, label_start).min(label_start + 64);
    let rel_close = find_bytes(&bytes[label_start..header_limit], PEM_DASHES)?;
    let label = &bytes[label_start..label_start + rel_close];
    if label.is_empty()
        || !label
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
        || !contains_ascii_case_insensitive(label, b"private key")
    {
        return None;
    }
    let body_start = label_start + rel_close + PEM_DASHES.len();
    let mut footer = Vec::with_capacity(PEM_END.len() + label.len() + PEM_DASHES.len());
    footer.extend_from_slice(PEM_END);
    footer.extend_from_slice(label);
    footer.extend_from_slice(PEM_DASHES);
    let end = find_bytes_case_insensitive(&bytes[body_start..], &footer)
        .map_or(bytes.len(), |rel| body_start + rel + footer.len());
    Some((at, end))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_bytes_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    find_bytes_case_insensitive(haystack, needle).is_some()
}

fn jwt_span(input: &str, at: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    if !bytes[at..].starts_with(b"eyJ") {
        return None;
    }
    if input[..at]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return None;
    }
    let mut end = bytes[at..]
        .iter()
        .position(|b| {
            !(b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'/' | b'='))
        })
        .map_or(bytes.len(), |n| at + n);
    while end > at && bytes[end - 1] == b'.' {
        end -= 1;
    }
    let mut parts = bytes[at..end].split(|&b| b == b'.');
    let (Some(header), Some(payload), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if header.is_empty() || payload.is_empty() || sig.is_empty() {
        return None;
    }
    Some((at, end))
}

fn standalone_scheme_span(input: &str, start: usize, after: usize) -> Option<(usize, usize)> {
    if input[..start]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
    {
        return None;
    }
    scheme_span(input.as_bytes(), after)
}

fn scheme_span(bytes: &[u8], after: usize) -> Option<(usize, usize)> {
    if !matches!(bytes.get(after), Some(b' ' | b'\t')) {
        return None;
    }
    let mut i = after;
    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }
    let start = i;
    let end = line_end(bytes, start);
    (end > start).then_some((start, end))
}

fn scheme_here(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let rest = &bytes[at..];
    for scheme in SCHEMES {
        let n = scheme.len();
        if rest.len() > n
            && rest[..n].eq_ignore_ascii_case(scheme.as_bytes())
            && matches!(rest[n], b' ' | b'\t')
        {
            return scheme_span(bytes, at + n);
        }
    }
    None
}

fn userinfo_span(bytes: &[u8], after: usize) -> Option<(usize, usize)> {
    let authority_end = bytes[after..]
        .iter()
        .position(|b| {
            matches!(
                b,
                b'/' | b'?'
                    | b'#'
                    | b' '
                    | b'\t'
                    | b'\r'
                    | b'\n'
                    | b'"'
                    | b'\''
                    | b'>'
                    | b')'
                    | b']'
                    | b'}'
                    | b','
            )
        })
        .map_or(bytes.len(), |n| after + n);
    let at = bytes[after..authority_end]
        .iter()
        .rposition(|&b| b == b'@')
        .map(|n| after + n)?;
    (at > after).then_some((after, at))
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    memchr::memchr2(b'\n', b'\r', &bytes[from..]).map_or(bytes.len(), |n| from + n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn red(input: &str) -> String {
        text(input).into_owned()
    }

    #[test]
    fn clean_text_is_borrowed() {
        assert!(matches!(
            text("context=prod cluster=eu-west kinds=142"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn redacts_ip_addresses_and_keeps_ports_and_url_paths() {
        for (input, expected) in [
            (
                "https://10.40.0.3:6443/api",
                format!("https://{REDACTED}:6443/api"),
            ),
            (
                "https://[fd00::3]:6443/api",
                format!("https://[{REDACTED}]:6443/api"),
            ),
            (
                "dial 192.0.2.1:443 failed",
                format!("dial {REDACTED}:443 failed"),
            ),
            ("peer:10.40.0.3", format!("peer:{REDACTED}")),
            (
                "address 2001:db8::1 rejected",
                format!("address {REDACTED} rejected"),
            ),
            (
                "address ::ffff:192.0.2.1 rejected",
                format!("address {REDACTED} rejected"),
            ),
            (
                "https://[fe80::1%25en0]:6443",
                format!("https://[{REDACTED}%25en0]:6443"),
            ),
            ("peer 192.0.2.1.", format!("peer {REDACTED}.")),
            (
                "192.0.2.1 and 198.51.100.2",
                format!("{REDACTED} and {REDACTED}"),
            ),
        ] {
            assert_eq!(red(input), expected, "{input}");
        }
        assert_eq!(
            red("https://admin:pw@10.40.0.3:6443/?token_value=private"),
            format!("https://{REDACTED}@{REDACTED}:6443/?token_value={REDACTED}")
        );
    }

    #[test]
    fn keeps_versions_timestamps_hostnames_and_invalid_addresses() {
        for value in [
            "v1.37.0",
            "v1.2.3.4",
            "2026-09-07T12:34:56.789Z",
            "https://api.example.com:6443",
            "999.1.2.3",
            "api.192.0.2.1.example",
        ] {
            assert!(matches!(text(value), Cow::Borrowed(_)), "{value}");
        }
    }

    #[test]
    fn redacts_key_value_credentials() {
        assert_eq!(
            red("token=abc123 next=1"),
            format!("token={REDACTED} next=1")
        );
        assert_eq!(red("password: hunter2"), format!("password: {REDACTED}"));
        assert_eq!(
            red(r#"{"client-secret": "s3cr3t", "user": "ana"}"#),
            format!(r#"{{"client-secret": "{REDACTED}", "user": "ana"}}"#)
        );
    }

    #[test]
    fn redacts_credential_keys_with_suffixes() {
        for key in [
            "token_value",
            "passwordText",
            "client-secret.data",
            "API_KEY_1",
        ] {
            assert_eq!(
                red(&format!("{key}=private123 next=1")),
                format!("{key}={REDACTED} next=1")
            );
        }
        assert_eq!(
            red("https://api.example/?token_value=private123&limit=5"),
            format!("https://api.example/?token_value={REDACTED}&limit=5")
        );
    }

    #[test]
    fn redacts_escaped_quotes_and_keeps_the_next_field() {
        for secret in [
            r#"abc\"private123"#,
            r"abc\\",
            r#"abc\\\"private123"#,
            "пароль",
        ] {
            let input = format!(r#"{{"password":"{secret}","user":"ana"}}"#);
            let output = red(&input);
            assert_eq!(
                output,
                format!(r#"{{"password":"{REDACTED}","user":"ana"}}"#)
            );
            let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
            assert_eq!(parsed["user"], "ana");
        }
        assert_eq!(
            red(r"password='abc\'private123' next=1"),
            format!("password='{REDACTED}' next=1")
        );
        assert_eq!(
            red(r#"password="abc\"private123"#),
            format!("password=\"{REDACTED}")
        );
    }

    #[test]
    fn redacts_kubeconfig_credential_fields() {
        for key in [
            "client-key-data",
            "client-certificate-data",
            "certificate-authority-data",
        ] {
            assert_eq!(
                red(&format!("{key}: LS0tLS1CRUdJTg==")),
                format!("{key}: {REDACTED}")
            );
        }
    }

    #[test]
    fn redacts_bearer_header_to_end_of_line() {
        assert_eq!(
            red("authorization: Bearer eyJhbGciOi.J9.sig"),
            format!("authorization: Bearer {REDACTED}")
        );
        assert_eq!(
            red("sent Bearer eyJhbGciOi with 3 retries\nnext line"),
            format!("sent Bearer {REDACTED}\nnext line")
        );
        assert_eq!(
            red("Authorization: Basic dXNlcjpwdw=="),
            format!("Authorization: Basic {REDACTED}")
        );
    }

    #[test]
    fn redacts_bare_jwt() {
        assert_eq!(
            red("stream failed: eyJhbGciOiJSUzI1NiJ9.e30.sig rejected"),
            format!("stream failed: {REDACTED} rejected")
        );
    }

    #[test]
    fn redacts_url_userinfo_only() {
        assert_eq!(
            red("https://admin:hunter2@api.example.com:6443/version"),
            format!("https://{REDACTED}@api.example.com:6443/version")
        );
        assert_eq!(
            red("https://api.example.com:6443/version"),
            "https://api.example.com:6443/version"
        );
    }

    #[test]
    fn keeps_resource_plurals_and_prose() {
        assert_eq!(
            red("event=watch.start kind=secrets ns=default"),
            "event=watch.start kind=secrets ns=default"
        );
        assert_eq!(red("kind=secret ns=default"), "kind=secret ns=default");
        assert_eq!(
            red("listing secrets is forbidden"),
            "listing secrets is forbidden"
        );
    }

    #[test]
    fn empty_values_are_left_alone() {
        assert_eq!(red("token="), "token=");
        assert_eq!(red("password"), "password");
    }

    #[test]
    fn redacts_every_occurrence() {
        assert_eq!(
            red("token=a password=b user=c apikey=d"),
            format!("token={REDACTED} password={REDACTED} user=c apikey={REDACTED}")
        );
    }

    #[test]
    fn is_credential_key_matches_case_insensitively() {
        assert!(is_credential_key("clientSecret"));
        assert!(is_credential_key("X-API-Key"));
        assert!(is_credential_key("private_key"));
        assert!(is_credential_key("client_key"));
        assert!(is_credential_key("Set-Cookie"));
        assert!(!is_credential_key("kubectl.kubernetes.io/restartedAt"));
    }

    #[test]
    fn redacts_ip_addresses_after_hex_suffix_words_and_trailing_colons() {
        for (input, expected) in [
            ("node:10.0.0.1", format!("node:{REDACTED}")),
            ("pod:10.0.0.1", format!("pod:{REDACTED}")),
            ("failed:10.40.0.3:6443", format!("failed:{REDACTED}:6443")),
            ("denied:192.168.1.1", format!("denied:{REDACTED}")),
            ("bad:10.0.0.1", format!("bad:{REDACTED}")),
            (
                "deadbeef:10.40.0.3:6443",
                format!("deadbeef:{REDACTED}:6443"),
            ),
            ("node:2001:db8::1", format!("node:{REDACTED}")),
            ("failed:::ffff:192.0.2.1", format!("failed:{REDACTED}")),
            (
                "dial tcp 10.40.0.3:6443: connect: connection refused",
                format!("dial tcp {REDACTED}:6443: connect: connection refused"),
            ),
            ("foo:bar:10.0.0.1", format!("foo:bar:{REDACTED}")),
            ("10.40.0.3:refused", format!("{REDACTED}:refused")),
            ("10.40.0.3:http", format!("{REDACTED}:http")),
            ("10.40.0.3:6443:tls", format!("{REDACTED}:6443:tls")),
            ("10.40.0.3:error", format!("{REDACTED}:error")),
            ("10.40.0.3:bad", format!("{REDACTED}:bad")),
            ("10.40.0.3:6443:dead", format!("{REDACTED}:6443:dead")),
            ("node:10.40.0.3:error", format!("node:{REDACTED}:error")),
            ("2001:db8::1:refused", format!("{REDACTED}:refused")),
            ("2001:db8::1:error", format!("{REDACTED}:error")),
            ("2001:db8:::refused", format!("{REDACTED}:refused")),
        ] {
            assert_eq!(red(input), expected, "{input}");
        }
        for keep in [
            "v1.2.3.4",
            "foo1.2.3.4",
            "foo::dead::beef",
            "foo::123",
            "foo::bar",
            "std::fmt",
            "aa:bb:cc:dd:ee:ff",
            "1:2:3:4:5:6:7:8:9",
            "10.0.0.1.example",
            "node:10.0.0.1.example",
            "2026-09-07T12:34:56.789Z",
        ] {
            assert!(matches!(text(keep), Cow::Borrowed(_)), "{keep}");
        }
    }

    #[test]
    fn redacts_escaped_json_credentials() {
        assert_eq!(
            red(r#"{\"token\":\"secret123\",\"user\":\"ana\"}"#),
            format!(r#"{{\"token\":\"{REDACTED}\",\"user\":\"ana\"}}"#)
        );
        assert_eq!(
            red(r#"{\"password\": \"hunter2\", \"ok\": true}"#),
            format!(r#"{{\"password\": \"{REDACTED}\", \"ok\": true}}"#)
        );
        assert_eq!(
            red(r#"{\"password\":\"abc\\\"def\",\"user\":\"ana\"}"#),
            format!(r#"{{\"password\":\"{REDACTED}\",\"user\":\"ana\"}}"#)
        );
        assert_eq!(
            red(r#"{\"password\":\"abc\\\\\",\"user\":\"ana\"}"#),
            format!(r#"{{\"password\":\"{REDACTED}\",\"user\":\"ana\"}}"#)
        );
        assert_eq!(
            red(r#"{"body":"{\"token\":\"secret123\"}"}"#),
            format!(r#"{{"body":"{{\"token\":\"{REDACTED}\"}}"}}"#)
        );
    }

    #[test]
    fn redacts_private_key_client_key_cookie_and_pem_blocks() {
        assert_eq!(
            red("private_key=abc123 client_key=def456 Cookie: sid=xyz"),
            format!("private_key={REDACTED} client_key={REDACTED} Cookie: {REDACTED}")
        );
        assert_eq!(
            red("Set-Cookie: session=abc; HttpOnly"),
            format!("Set-Cookie: {REDACTED}; HttpOnly")
        );
        let pem = "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\nafter";
        assert_eq!(red(pem), format!("before\n{REDACTED}\nafter"));

        let openssh = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjE=\n-----END OPENSSH PRIVATE KEY-----";
        assert_eq!(red(openssh), REDACTED);

        let truncated = "leak: -----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49";
        assert_eq!(red(truncated), format!("leak: {REDACTED}"));

        let with_key = "private_key: -----BEGIN EC PRIVATE KEY-----\nMHcCAQEE\n-----END EC PRIVATE KEY-----\nnext=1";
        assert_eq!(red(with_key), format!("private_key: {REDACTED}\nnext=1"));

        let cert = "-----BEGIN CERTIFICATE-----\nMIIDXTCCAkWg\n-----END CERTIFICATE-----";
        assert!(matches!(text(cert), Cow::Borrowed(_)), "certs stay intact");
    }

    #[test]
    fn redacts_yaml_block_scalars_and_cli_flags() {
        let yaml = "password: |\n  line-one\n  line-two\nuser: ana\n";
        assert_eq!(red(yaml), format!("password: |\n  {REDACTED}\nuser: ana\n"));
        let indented = "  db:\n    api_token: |-\n      tok-1\n\n      tok-2\n    host: db\n";
        assert_eq!(
            red(indented),
            format!("  db:\n    api_token: |-\n      {REDACTED}\n    host: db\n")
        );
        assert_eq!(red("password: |\nuser: ana\n"), "password: |\nuser: ana\n");

        let explicit_indent = "password: |2\n    indented-first\n  second-secret\nuser: ana\n";
        assert_eq!(
            red(explicit_indent),
            format!("password: |2\n  {REDACTED}\nuser: ana\n")
        );
        let explicit_nested = "  db:\n    password: |-2\n        indented-first\n      second-secret\n    user: ana\n";
        assert_eq!(
            red(explicit_nested),
            format!("  db:\n    password: |-2\n      {REDACTED}\n    user: ana\n")
        );
        assert_eq!(
            red("password: |2\n user: ana\n"),
            "password: |2\n user: ana\n"
        );

        assert_eq!(
            red("kubectl --token s3cr3t-val get pods"),
            format!("kubectl --token {REDACTED} get pods")
        );
        assert_eq!(
            red("app --password 'my secret' --host db"),
            format!("app --password '{REDACTED}' --host db")
        );
        assert_eq!(red("app --password --help"), "app --password --help");
        assert_eq!(
            red("kube-apiserver --enable-bootstrap-token-auth true"),
            "kube-apiserver --enable-bootstrap-token-auth true"
        );
    }

    #[test]
    fn redacts_url_userinfo_containing_at_sign() {
        assert_eq!(
            red("https://user:p@ssword@api.example.com/v1"),
            format!("https://{REDACTED}@api.example.com/v1")
        );
        assert_eq!(
            red("postgres://admin:p@ss@word@db.example.com:5432/app"),
            format!("postgres://{REDACTED}@db.example.com:5432/app")
        );
        assert_eq!(
            red(r#"{"url":"https://api.example.com","email":"ana@example.com"}"#),
            r#"{"url":"https://api.example.com","email":"ana@example.com"}"#
        );
    }

    #[test]
    fn specials_respect_word_boundaries_and_jwt_shape() {
        for keep in [
            "basically working fine",
            "basic-auth is configured",
            "subbasic mode enabled",
            "my_basic setting",
            "bearer-auth disabled",
            "Reykjavik cluster",
            "eyJnotajwt",
            "eyJonly.onedot",
            "eyJ..empty",
            "foo_eyJhbGciOiJSUzI1NiJ9.e30.sig",
        ] {
            assert!(matches!(text(keep), Cow::Borrowed(_)), "{keep}");
        }
        assert_eq!(
            red("bearer-token=abc123"),
            format!("bearer-token={REDACTED}")
        );
        assert_eq!(
            red("Authorization: Basic dXNlcjpwYXNz"),
            format!("Authorization: Basic {REDACTED}")
        );
        assert_eq!(red("Basic dXNlcjpwYXNz"), format!("Basic {REDACTED}"));
        assert_eq!(
            red("Bearer eyJhbGciOiJSUzI1NiJ9.e30.sig"),
            format!("Bearer {REDACTED}")
        );
        assert_eq!(
            red("jwt=eyJhbGciOiJSUzI1NiJ9.e30.sig."),
            format!("jwt={REDACTED}.")
        );
    }
}
