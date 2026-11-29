//! Log-view filter matching: substring, regex, and inverse.
//!
//! The `/` filter in the logs view accepts three forms, so a busy stream can be
//! narrowed the way you'd expect from `grep`:
//!
//! - `text`        — case-insensitive substring (the default)
//! - `/re/`        — a regular expression (case-insensitive)
//! - `!text`,`!/re/` — inverse: keep the lines that *don't* match
//!
//! An empty filter matches everything. A malformed regex matches nothing and is
//! flagged via [`LogMatcher::is_error`] so the view can say so instead of
//! silently hiding the whole buffer.

/// Severity detected with the same format rules as log colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Debug,
    Other,
}

pub fn is_warning_or_error(line: &str) -> bool {
    matches!(severity(line), Severity::Warning | Severity::Error)
}

pub fn severity(line: &str) -> Severity {
    let line = crate::ui::strip_ansi_if_present(line);
    let body = log_body(&line);
    // Structured logs: read the level field directly (authoritative; a later
    // "…error…" in the message can't override it).
    let structured = json_level(body);
    if let JsonLevel::Object(Some(severity)) = structured {
        return severity;
    }
    // A JSON object without a usable top-level level keeps the text scan
    // (`"msg":"request error: …"`), but a nested level is not its level;
    // a complete object followed by trailing plain text (`{"level":30} WARN …`)
    // also stays plain text.
    if matches!(structured, JsonLevel::NotJson)
        && let Some(severity) = json_field_severity(&line)
    {
        return severity;
    }
    // Source labels and timestamps are skipped before the klog level.
    if klog_level(body, 'e') || klog_level(body, 'f') {
        return Severity::Error;
    }
    if klog_level(body, 'w') {
        return Severity::Warning;
    }
    // Otherwise the leftmost level marker wins, since the level precedes the
    // message; so a later "…the last error:" can't override a `warn` level.
    text_severity(&line)
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Severity for a level token (ASCII case-insensitive).
pub(crate) fn parse_level(level: &str) -> Severity {
    if starts_with_ignore_ascii_case(level, "err")
        || starts_with_ignore_ascii_case(level, "fatal")
        || starts_with_ignore_ascii_case(level, "crit")
        || starts_with_ignore_ascii_case(level, "panic")
    {
        Severity::Error
    } else if starts_with_ignore_ascii_case(level, "warn") {
        Severity::Warning
    } else if starts_with_ignore_ascii_case(level, "debug")
        || starts_with_ignore_ascii_case(level, "trace")
    {
        Severity::Debug
    } else {
        Severity::Other
    }
}

fn text_severity(line: &str) -> Severity {
    static MATCHER: std::sync::OnceLock<aho_corasick::AhoCorasick> = std::sync::OnceLock::new();
    const PATTERNS: &[(&str, Severity)] = &[
        (" error", Severity::Error),
        ("\terror", Severity::Error),
        ("zerror", Severity::Error),
        ("level=error", Severity::Error),
        (" fatal", Severity::Error),
        ("zfatal", Severity::Error),
        (" panic", Severity::Error),
        (" warn", Severity::Warning),
        ("\twarn", Severity::Warning),
        ("zwarn", Severity::Warning),
        ("level=warn", Severity::Warning),
        (" debug", Severity::Debug),
        ("\tdebug", Severity::Debug),
        ("zdebug", Severity::Debug),
        (" trace", Severity::Debug),
        ("ztrace", Severity::Debug),
        ("level=debug", Severity::Debug),
    ];
    let ac = MATCHER.get_or_init(|| {
        aho_corasick::AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .match_kind(aho_corasick::MatchKind::LeftmostFirst)
            .build(PATTERNS.iter().map(|(pat, _)| *pat))
            .expect("static severity patterns compile")
    });
    ac.find(line.as_bytes())
        .map_or(Severity::Other, |m| PATTERNS[m.pattern().as_usize()].1)
}

/// Read a JSON `"level"`, `"lvl"`, or `"severity"` field (string or pino
/// numeric level) from a non-JSON or truncated line without heap allocation.
fn json_field_severity(line: &str) -> Option<Severity> {
    json_field_key(line, b"\"level\"")
        .or_else(|| json_field_key(line, b"\"lvl\""))
        .or_else(|| json_field_key(line, b"\"severity\""))
}

fn json_field_key(line: &str, needle: &[u8]) -> Option<Severity> {
    let bytes = line.as_bytes();
    let mut offset = 0;
    while offset + needle.len() <= bytes.len() {
        let rel = bytes[offset..]
            .windows(needle.len())
            .position(|w| w.eq_ignore_ascii_case(needle))?;
        let after = offset + rel + needle.len();
        offset = after;
        let rest = line[after..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let rest = rest.trim_start();
        if let Some(rest) = rest.strip_prefix('"') {
            let end = rest.find('"')?;
            return Some(parse_level(&rest[..end]));
        }
        if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            let end = rest
                .bytes()
                .position(|b| !b.is_ascii_digit())
                .unwrap_or(rest.len());
            let valid_term = rest
                .as_bytes()
                .get(end)
                .is_none_or(|b| matches!(b, b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n'));
            if valid_term
                && let Ok(n) = rest[..end].parse::<u64>()
                && matches!(n, 10 | 20 | 30 | 40 | 50 | 60)
            {
                return Some(numeric_level(n));
            }
        }
    }
    None
}

enum JsonLevel {
    Object(Option<Severity>),
    TrailingText,
    NotJson,
}

/// The top-level `level`, `lvl`, or `severity` of a JSON log line: a string
/// such as `"warn"`, or a whole number as pino writes it. Nested fields are
/// ignored and a repeated key keeps its last value, as in record view. The
/// line is scanned without building a value, so a long record costs one pass.
fn json_level(body: &str) -> JsonLevel {
    use serde::Deserializer as _;
    struct Levels;
    impl<'de> serde::de::Visitor<'de> for Levels {
        type Value = (Option<Level>, Option<Level>, Option<Level>);

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let (mut level, mut lvl, mut severity) = (None, None, None);
            while let Some(key) = map.next_key::<std::borrow::Cow<str>>()? {
                if key.eq_ignore_ascii_case("level") {
                    level = Some(map.next_value()?);
                } else if key.eq_ignore_ascii_case("lvl") {
                    lvl = Some(map.next_value()?);
                } else if key.eq_ignore_ascii_case("severity") {
                    severity = Some(map.next_value()?);
                } else {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
            Ok((level, lvl, severity))
        }
    }
    let body = body.trim_start();
    if !body.starts_with('{') {
        return JsonLevel::NotJson;
    }
    let mut deserializer = serde_json::Deserializer::from_str(body);
    let Ok((level, lvl, severity)) = (&mut deserializer).deserialize_map(Levels) else {
        return JsonLevel::NotJson;
    };
    if deserializer.end().is_err() {
        return JsonLevel::TrailingText;
    }
    JsonLevel::Object(
        level
            .and_then(|l| l.0)
            .or_else(|| lvl.and_then(|l| l.0))
            .or_else(|| severity.and_then(|l| l.0)),
    )
}

/// A `level`, `lvl`, or `severity` value. Only a string or a whole number is a
/// level; any other value is skipped without being built.
struct Level(Option<Severity>);

impl<'de> serde::Deserialize<'de> for Level {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Level;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a log level")
            }

            fn visit_str<E>(self, level: &str) -> Result<Level, E> {
                Ok(Level(Some(parse_level(level))))
            }

            fn visit_u64<E>(self, level: u64) -> Result<Level, E> {
                Ok(Level(Some(numeric_level(level))))
            }

            fn visit_i64<E>(self, _: i64) -> Result<Level, E> {
                Ok(Level(None))
            }

            fn visit_f64<E>(self, _: f64) -> Result<Level, E> {
                Ok(Level(None))
            }

            fn visit_bool<E>(self, _: bool) -> Result<Level, E> {
                Ok(Level(None))
            }

            fn visit_unit<E>(self) -> Result<Level, E> {
                Ok(Level(None))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Level, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(Level(None))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Level, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(Level(None))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// pino and bunyan write levels as numbers: 10 trace, 20 debug, 30 info,
/// 40 warn, 50 error, 60 fatal.
fn numeric_level(level: u64) -> Severity {
    match level {
        10 | 20 => Severity::Debug,
        40 => Severity::Warning,
        50 | 60 => Severity::Error,
        _ => Severity::Other,
    }
}

fn log_body(mut line: &str) -> &str {
    if line.starts_with('[')
        && let Some((_, rest)) = line.split_once("] ")
    {
        line = rest;
    }
    if let Some((timestamp, rest)) = line.split_once(' ')
        && timestamp.parse::<k8s_openapi::jiff::Timestamp>().is_ok()
    {
        line = rest;
    }
    line
}

/// Check for a klog level marker at the start of the message.
fn klog_level(line: &str, level: char) -> bool {
    // `E0627 12:00:00`: level, MMDD, space, HH:MM:SS.
    let b = line.as_bytes();
    let field = |i: usize, range: std::ops::RangeInclusive<u8>| {
        b[i].is_ascii_digit()
            && b[i + 1].is_ascii_digit()
            && range.contains(&((b[i] - b'0') * 10 + b[i + 1] - b'0'))
    };
    b.len() >= 14
        && (b[0] as char).eq_ignore_ascii_case(&level)
        && field(1, 1..=12)
        && field(3, 1..=31)
        && b[5] == b' '
        && field(6, 0..=23)
        && b[8] == b':'
        && field(9, 0..=59)
        && b[11] == b':'
        && field(12, 0..=59)
}

/// A compiled log filter. Cheap to query per line; build once when the filter
/// text changes.
pub struct LogMatcher {
    negate: bool,
    kind: Kind,
}

/// A compiled case-insensitive substring test.
///
/// Built once per filter change and queried per line. Also used on its own by
/// the document search (`/` in a YAML/describe/events view), which wants plain
/// substring semantics without the `!`/`/re/` grammar [`LogMatcher`] adds, and
/// by the row filter's `"quoted"` terms.
#[derive(Clone)]
pub enum Substring {
    /// ASCII pattern, matched by an Aho-Corasick automaton. For a single
    /// pattern the crate picks its `memmem`/Teddy prefilter, which is
    /// SSE2/AVX2 on x86-64 and NEON on aarch64 with a scalar fallback — chosen
    /// at runtime, so one binary stays correct on every release target.
    /// Replaces a hand-rolled sliding-window compare that re-scanned every
    /// byte offset of every line, every frame.
    Ascii(Box<aho_corasick::AhoCorasick>),
    /// Pattern whose *lowercased* form is not ASCII, so matching needs full
    /// Unicode case folding. Stored lowercased.
    Unicode(String),
}

impl Substring {
    /// Compile `pat` (which must not be empty).
    pub fn new(pat: &str) -> Self {
        // Lowercase first, then decide: Unicode lowercasing can land on ASCII
        // (the Kelvin sign U+212A lowercases to plain `k`), so the test has to
        // be on the folded form, not the input.
        let folded = pat.to_lowercase();
        if folded.is_ascii() {
            match aho_corasick::AhoCorasick::builder()
                .ascii_case_insensitive(true)
                .build([folded.as_bytes()])
            {
                Ok(ac) => return Substring::Ascii(Box::new(ac)),
                // Construction only fails on pathological pattern sets; a
                // single literal can't hit that, but fall back rather than
                // panic on a user-supplied filter.
                Err(_) => return Substring::Unicode(folded),
            }
        }
        Substring::Unicode(folded)
    }

    pub fn matches(&self, line: &str) -> bool {
        match self {
            // ASCII bytes can't occur inside a multi-byte UTF-8 sequence, so
            // searching raw bytes is exact on any line — no allocation, and no
            // UTF-8 boundary check needed.
            Substring::Ascii(ac) => ac.is_match(line.as_bytes()),
            Substring::Unicode(s) => {
                // A folded pattern containing a non-ASCII character cannot
                // occur in a pure-ASCII line (lowercasing ASCII yields ASCII).
                // Rejecting those without folding keeps the common case
                // allocation-free — this arm used to lowercase every line in
                // the buffer on every frame.
                !line.is_ascii() && line.to_lowercase().contains(s)
            }
        }
    }
}

enum Kind {
    /// Empty filter — everything matches.
    All,
    Substr(Substring),
    Regex(regex::Regex),
    /// A `/…/` that failed to compile.
    BadRegex,
}

impl Default for LogMatcher {
    fn default() -> Self {
        LogMatcher {
            negate: false,
            kind: Kind::All,
        }
    }
}

impl LogMatcher {
    /// Compile `input` into a matcher. Never fails — a bad regex becomes a
    /// [`Kind::BadRegex`] that matches nothing.
    pub fn new(input: &str) -> Self {
        let (negate, rest) = match input.strip_prefix('!') {
            Some(r) => (true, r),
            None => (false, input),
        };
        if rest.is_empty() {
            // `` → All; `!` alone → negate All (matches nothing), which reads
            // as "hide everything", a reasonable literal interpretation.
            return LogMatcher {
                negate,
                kind: Kind::All,
            };
        }
        // `/pattern/` (at least the two slashes) is a regex.
        let kind = if rest.len() >= 2 && rest.starts_with('/') && rest.ends_with('/') {
            let pattern = &rest[1..rest.len() - 1];
            match regex::RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
            {
                Ok(re) => Kind::Regex(re),
                Err(_) => Kind::BadRegex,
            }
        } else {
            Kind::Substr(Substring::new(rest))
        };
        LogMatcher { negate, kind }
    }

    /// Whether `line` passes the filter.
    pub fn matches(&self, line: &str) -> bool {
        self.matches_shown(line, None)
    }

    /// Whether a line passes the filter, by its original text or by the text
    /// the view shows in its place (a record row). A negated filter hides the
    /// line if either form matches.
    pub fn matches_shown(&self, line: &str, shown: Option<&str>) -> bool {
        // A broken regex hides everything (and `is_error` lets the UI explain),
        // regardless of negation — negating a typo shouldn't reveal the buffer.
        if matches!(self.kind, Kind::BadRegex) {
            return false;
        }
        let base = self.is_match(line) || shown.is_some_and(|shown| self.is_match(shown));
        base ^ self.negate
    }

    fn is_match(&self, line: &str) -> bool {
        if matches!(self.kind, Kind::All) {
            return true;
        }
        // Match the text the view shows, not its color codes.
        let line = crate::ui::strip_ansi_if_present(line);
        let line = line.as_ref();
        match &self.kind {
            Kind::All => true,
            Kind::Substr(s) => s.matches(line),
            Kind::Regex(re) => re.is_match(line),
            Kind::BadRegex => false,
        }
    }

    /// True when the filter is a `/…/` regex that didn't compile.
    pub fn is_error(&self) -> bool {
        matches!(self.kind, Kind::BadRegex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_levels_follow_the_top_level_field() {
        let sev = |line: &str| severity(line);
        assert_eq!(sev(r#"{"level":10,"msg":"x"}"#), Severity::Debug);
        assert_eq!(sev(r#"{"level":20,"msg":"x"}"#), Severity::Debug);
        assert_eq!(sev(r#"{"level":30,"msg":"x"}"#), Severity::Other);
        assert_eq!(sev(r#"{"level":40,"msg":"x"}"#), Severity::Warning);
        assert_eq!(sev(r#"{"level":50,"msg":"x"}"#), Severity::Error);
        assert_eq!(sev(r#"{"level":60,"msg":"x"}"#), Severity::Error);
        // A nested level is not the record's level.
        assert_eq!(
            sev(r#"{"context":{"level":50},"level":30,"msg":"ok"}"#),
            Severity::Other
        );
        assert_eq!(
            sev(r#"{"context":{"level":20},"level":"warn","msg":"x"}"#),
            Severity::Warning
        );
        // A repeated key keeps its last value, as record view does.
        assert_eq!(sev(r#"{"level":30,"level":50,"msg":"x"}"#), Severity::Error);
        // Only whole numbers are levels.
        assert_eq!(sev(r#"{"level":50.5,"msg":"ok"}"#), Severity::Other);
        assert_eq!(sev(r#"{"level":50e0,"msg":"ok"}"#), Severity::Other);
        // A nested level is not used when the top-level one is missing or
        // unusable, but the text still is.
        assert_eq!(
            sev(r#"{"context":{"level":"error"},"level":null,"msg":"ok"}"#),
            Severity::Other
        );
        assert_eq!(
            sev(r#"{"context":{"level":"error"},"msg":"ok"}"#),
            Severity::Other
        );
        assert_eq!(sev(r#"{"msg":"request error: timeout"}"#), Severity::Error);
        // Any other value is not a level, and the text scan still runs.
        assert_eq!(sev(r#"{"level":-50,"msg":"ok"}"#), Severity::Other);
        assert_eq!(sev(r#"{"level":true,"msg":"ok"}"#), Severity::Other);
        assert_eq!(
            sev(r#"{"level":{"name":"error"},"msg":"ok"}"#),
            Severity::Other
        );
        assert_eq!(
            sev(r#"{"level":["error"],"msg":"request error: x"}"#),
            Severity::Error
        );
        let deep = format!(r#"{{"level":[{}],"msg":"ok"}}"#, "0,".repeat(200_000) + "0");
        assert_eq!(sev(&deep), Severity::Other);
        // Text after the object makes the line plain text.
        assert_eq!(sev(r#"{"level":30} WARN failed"#), Severity::Warning);
        // Source labels in front of the JSON are skipped.
        assert_eq!(sev(r#"[api] {"level":50,"msg":"x"}"#), Severity::Error);
        // Leading whitespace does not hide the level.
        assert_eq!(sev(r#"  {"level":50,"msg":"x"}"#), Severity::Error);
        assert_eq!(sev("\t{\"level\":40,\"msg\":\"x\"}"), Severity::Warning);
        // Neither does a long record.
        let long = format!(r#"{{"level":50,"msg":"{}"}}"#, "x".repeat(200_000));
        assert_eq!(sev(&long), Severity::Error);
        let long = format!(r#"{{"msg":"{}","level":"warn"}}"#, "x".repeat(200_000));
        assert_eq!(sev(&long), Severity::Warning);
    }

    #[test]
    fn empty_matches_everything() {
        let m = LogMatcher::new("");
        assert!(m.matches("anything"));
        assert!(!m.is_error());
    }

    #[test]
    fn substring_is_case_insensitive() {
        let m = LogMatcher::new("Error");
        assert!(m.matches("an ERROR happened"));
        assert!(!m.matches("all good"));
    }

    #[test]
    fn inverse_substring_hides_matches() {
        let m = LogMatcher::new("!health");
        assert!(!m.matches("GET /healthz 200"));
        assert!(m.matches("GET /api 500"));
    }

    #[test]
    fn regex_matches_and_is_case_insensitive() {
        let m = LogMatcher::new("/level=(warn|error)/");
        assert!(m.matches("ts=1 level=ERROR msg=boom"));
        assert!(!m.matches("ts=1 level=info msg=ok"));
    }

    #[test]
    fn inverse_regex() {
        let m = LogMatcher::new("!/2\\d\\d/");
        assert!(!m.matches("status 200"));
        assert!(m.matches("status 503"));
    }

    #[test]
    fn bad_regex_matches_nothing_and_flags_error() {
        let m = LogMatcher::new("/[unclosed/");
        assert!(m.is_error());
        assert!(!m.matches("anything"));
        // Even negated, a broken regex hides everything.
        let n = LogMatcher::new("!/[unclosed/");
        assert!(!n.matches("anything"));
    }

    #[test]
    fn slashes_need_both_ends_to_be_a_regex() {
        // A single leading slash is a literal substring, not a regex.
        let m = LogMatcher::new("/api");
        assert!(m.matches("GET /api/v1"));
        assert!(!m.is_error());
    }

    #[test]
    fn substring_matches_at_the_very_start_and_end_of_a_line() {
        let m = LogMatcher::new("abc");
        assert!(m.matches("abc trailing"));
        assert!(m.matches("leading abc"));
        assert!(m.matches("abc"));
        assert!(!m.matches("ab"));
    }

    #[test]
    fn pattern_longer_than_the_line_does_not_match() {
        let m = LogMatcher::new("a-very-long-pattern");
        assert!(!m.matches("short"));
        assert!(!m.matches(""));
    }

    #[test]
    fn ascii_pattern_is_exact_against_multibyte_lines() {
        // An ASCII byte can never occur inside a multi-byte UTF-8 sequence,
        // so a byte search must not produce a false positive mid-character.
        let m = LogMatcher::new("temp");
        assert!(m.matches("日本語 temp 測定"));
        assert!(!m.matches("日本語のログ行"));
    }

    #[test]
    fn non_ascii_pattern_folds_with_unicode_rules() {
        let m = LogMatcher::new("ÜBER");
        assert!(m.matches("etwas über den wolken"));
        assert!(!m.matches("nothing relevant"));
        // A non-ASCII pattern can never occur in a pure-ASCII line; the fast
        // reject for that case must not change the answer.
        assert!(!m.matches("plain ascii line"));
    }

    #[test]
    fn non_ascii_pattern_inverted() {
        let m = LogMatcher::new("!über");
        assert!(!m.matches("etwas ÜBER den wolken"));
        assert!(m.matches("plain ascii line"));
    }

    /// Unicode lowercasing can map a non-ASCII character onto ASCII — the
    /// Kelvin sign (U+212A) folds to a plain `k`. The ASCII/Unicode split is
    /// therefore decided on the *folded* pattern, not the raw input.
    #[test]
    fn pattern_that_folds_from_non_ascii_to_ascii_still_matches_ascii_lines() {
        let m = LogMatcher::new("\u{212A}elvin");
        assert!(m.matches("temperature in kelvin"));
        assert!(m.matches("Temperature in KELVIN"));
    }

    #[test]
    fn severity_handles_lvl_truncated_pino_and_leftmost_case_insensitive_markers() {
        assert_eq!(severity(r#"{"lvl":40,"msg":"slow"}"#), Severity::Warning);
        assert_eq!(severity(r#"{"lvl":50,"msg":"boom"}"#), Severity::Error);
        assert_eq!(severity(r#"{"lvl":60,"msg":"fatal"}"#), Severity::Error);
        assert_eq!(
            severity(r#"{"lvl":"WARN","msg":"slow"}"#),
            Severity::Warning
        );
        assert_eq!(
            severity(r#"app: {"level":50,"msg":"truncated"#),
            Severity::Error
        );
        assert_eq!(
            severity(r#"app: {"level":40,"msg":"truncated"#),
            Severity::Warning
        );
        // Truncated or prefixed pino INFO (30) must not fall through to text
        // scanning and misclassify "error" in the message body.
        assert_eq!(
            severity(r#"{"level":30,"msg":"request error: truncated"#),
            Severity::Other
        );
        assert_eq!(
            severity(r#"app: {"level":30,"msg":"request error: ok"}"#),
            Severity::Other
        );
        // Unusable `level` (null) must not shadow a valid `severity` / `lvl`.
        assert_eq!(
            severity(r#"{"level":null,"severity":"ERROR","msg":"ok"}"#),
            Severity::Error
        );
        assert_eq!(
            severity(r#"{"level":null,"lvl":40,"msg":"ok"}"#),
            Severity::Warning
        );
        assert_eq!(severity(r#"app: {"level":500,"msg":"ok"#), Severity::Other);
        assert_eq!(
            severity("2026-01-01T00:00:00Z WARN retrying after ERROR"),
            Severity::Warning
        );
        assert_eq!(
            severity("2026-01-01T00:00:00Z level=ERROR after warn"),
            Severity::Error
        );
        assert_eq!(
            severity("2026-01-01T00:00:00Z DEBUG tracing error path"),
            Severity::Debug
        );
    }
}
