use super::*;

#[derive(Default)]
pub(super) struct LogLineMeta {
    sort_time: Option<i128>,
    pub(super) pretty: Option<String>,
    record: Option<String>,
    record_parts: Vec<RecordSpan>,
    record_body_len: usize,
    record_severity: Option<crate::logfilter::Severity>,
    checked_json: bool,
    pub(super) json_charge: usize,
    timestamp: Option<(usize, String)>,
}

pub(super) const MAX_LOG_LINE_BYTES: usize = 256 * 1024;
pub(super) const MAX_LOG_BATCH_BYTES: usize = 1024 * 1024;
pub(super) const MAX_LOG_BUFFER_BYTES: usize = 32 * 1024 * 1024;
pub(super) const TRUNCATED_SUFFIX: &str = "… [truncated]";

pub(super) fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub(super) fn truncate_log_line(mut line: String, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line;
    }
    let keep = max_bytes.saturating_sub(TRUNCATED_SUFFIX.len());
    let end = floor_char_boundary(&line, keep);
    line.truncate(end);
    if max_bytes >= TRUNCATED_SUFFIX.len() {
        line.push_str(TRUNCATED_SUFFIX);
    }
    line
}

fn source_prefix_end(line: &str) -> usize {
    line.strip_prefix('[')
        .and_then(|rest| {
            let end = rest.find("] ")?;
            let label = &rest[..end];
            (!label.is_empty()
                && !rest[end + 2..].trim().is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-:".contains(&b)))
            .then_some(end + 3)
        })
        .unwrap_or(0)
}

impl LogLineMeta {
    fn parse(line: &str, fallback: Option<i128>) -> Self {
        let start = source_prefix_end(line);
        let end = line[start..]
            .find(' ')
            .map_or(line.len(), |end| start + end);
        let Ok(time) = line[start..end].parse::<k8s_openapi::jiff::Timestamp>() else {
            return Self {
                sort_time: Some(
                    fallback.unwrap_or_else(|| k8s_openapi::jiff::Timestamp::now().as_nanosecond()),
                ),
                timestamp: None,
                ..Self::default()
            };
        };
        let end = (end + 1).min(line.len());
        Self {
            sort_time: Some(time.as_nanosecond()),
            timestamp: Some((start, line[start..end].to_owned())),
            ..Self::default()
        }
    }

    pub(super) fn record_level_severity(&self) -> Option<crate::logfilter::Severity> {
        self.record.as_ref()?;
        self.record_severity
    }
}

pub(super) const JSON_CACHE_LIMIT: usize = 8 * 1024 * 1024;
const JSON_RECORD_LIMIT: usize = 4096;

impl LogLineMeta {
    fn format_json(&mut self, line: &str, budget: &mut usize, time: &RecordTime) {
        if self.checked_json {
            return;
        }
        self.checked_json = true;
        if line.len() > JSON_RECORD_LIMIT || line.len() > *budget {
            return;
        }
        *budget -= line.len();
        self.json_charge = line.len();
        let source_end = source_prefix_end(line);
        let time_end = self
            .timestamp
            .as_ref()
            .map_or(source_end, |(start, timestamp)| {
                if line.get(*start..).is_some_and(|s| s.starts_with(timestamp)) {
                    start + timestamp.len()
                } else {
                    source_end
                }
            });
        let payload = line[time_end..].trim();
        if !payload.starts_with(['{', '[']) {
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
            return;
        };
        let timestamp_reserve = self
            .timestamp
            .as_ref()
            .map_or(0, |(_, timestamp)| timestamp.len());
        let mut cache = |text: String, extra: usize| {
            let charge = text.len() + time_end + timestamp_reserve + extra;
            if charge > *budget {
                return None;
            }
            *budget -= charge;
            self.json_charge += charge;
            Some(format!("{}{}", &line[..time_end], text))
        };
        let record = serde_json::from_str(payload)
            .ok()
            .and_then(|ordered| render_record(&ordered, time));
        let record_severity = record.as_ref().and_then(|row| row.severity);
        let record = record.and_then(|mut row| {
            row.parts.shrink_to_fit();
            let parts = row.parts.capacity() * std::mem::size_of::<RecordSpan>();
            let body_len = row.text.len();
            Some((cache(row.text, parts)?, (row.parts, body_len)))
        });
        let (record, record_parts) = record.unzip();
        let pretty = serde_json::to_string_pretty(&value)
            .ok()
            .and_then(|text| cache(text, 0));
        self.record_severity = record_severity;
        self.record = record;
        (self.record_parts, self.record_body_len) = record_parts.unwrap_or_default();
        self.pretty = pretty;
    }

    fn clear_json(&mut self) -> usize {
        let charge = self.json_charge;
        self.pretty = None;
        self.record = None;
        self.record_parts = Vec::new();
        self.record_body_len = 0;
        self.record_severity = None;
        self.checked_json = false;
        self.json_charge = 0;
        charge
    }

    pub(super) fn display(&self, view: JsonView) -> Option<&str> {
        match view {
            JsonView::Raw => None,
            JsonView::Record => self.record.as_deref(),
            JsonView::Pretty => self.pretty.as_deref(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JsonView {
    #[default]
    Raw,
    Record,
    Pretty,
}

impl JsonView {
    pub fn from_config(name: &str) -> Self {
        match name {
            "record" => Self::Record,
            "pretty" => Self::Pretty,
            _ => Self::Raw,
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Raw => Self::Record,
            Self::Record => Self::Pretty,
            Self::Pretty => Self::Raw,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Record => "record",
            Self::Pretty => "pretty",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordTime {
    format: Option<String>,
    local: bool,
}

impl RecordTime {
    pub fn from_config(cfg: &crate::config::LogsConfig) -> Self {
        Self {
            format: cfg
                .record_time_format
                .clone()
                .filter(|format| crate::config::check_record_time_format(format).is_ok()),
            local: cfg.record_time_zone == "local",
        }
    }

    fn render(&self, time: jiff::Timestamp) -> Option<String> {
        let format = self.format.as_deref()?;
        let zone = if self.local {
            jiff::tz::TimeZone::system()
        } else {
            jiff::tz::TimeZone::UTC
        };
        let text = jiff::fmt::strtime::format(format, &time.to_zoned_datetime(zone)).ok()?;
        Some(record_text(&text).into_owned())
    }
}

const RECORD_TIME_KEYS: &[&str] = &["time", "ts", "timestamp", "@timestamp"];
const RECORD_LEVEL_KEYS: &[&str] = &["level", "lvl", "severity"];
const RECORD_MESSAGE_KEYS: &[&str] = &["msg", "message"];
// Only `logger` (zap, logr): `name` is the reconciled object in
// controller-runtime logs, and `component` is often a plain field.
const RECORD_LOGGER_KEYS: &[&str] = &["logger"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordPart {
    Time,
    Level,
    Logger,
    Message,
    Separator,
    Key,
    Text,
    Quoted,
    Number,
    Bool,
    Null,
    Json,
}

pub type RecordSpan = (std::ops::Range<usize>, RecordPart);

struct RecordRow {
    text: String,
    parts: Vec<RecordSpan>,
    severity: Option<crate::logfilter::Severity>,
}

impl RecordRow {
    fn push(&mut self, part: &str, kind: RecordPart) {
        if !self.text.is_empty() {
            self.text.push(' ');
        }
        let start = self.text.len();
        self.text.push_str(part);
        self.parts.push((start..self.text.len(), kind));
    }

    fn push_fields<'a>(&mut self, fields: impl Iterator<Item = &'a (String, Ordered)>) {
        let mut leaves = Vec::new();
        let mut left = RECORD_FLATTEN_FIELDS;
        for (key, value) in fields {
            record_leaves(vec![key.as_str()], value, 1, &mut left, &mut leaves);
        }
        let mut paths: std::collections::HashMap<String, &[&str]> = Default::default();
        let mut ambiguous = std::collections::HashSet::new();
        for (path, _) in &leaves {
            let joined = path.join(".");
            match paths.get(&joined) {
                Some(other) if *other != path.as_slice() => {
                    ambiguous.insert(joined);
                }
                Some(_) => {}
                None => {
                    paths.insert(joined, path);
                }
            }
        }
        for (path, value) in &leaves {
            let quote = ambiguous.contains(&path.join("."));
            let key = path
                .iter()
                .map(|segment| {
                    if quote && segment.contains('.') {
                        serde_json::Value::from(*segment).to_string().into()
                    } else {
                        record_key(segment)
                    }
                })
                .collect::<Vec<_>>()
                .join(".");
            self.push(&format!("{key}="), RecordPart::Key);
            let (text, kind) = record_value(value);
            let start = self.text.len();
            self.text.push_str(&text);
            self.parts.push((start..self.text.len(), kind));
        }
    }
}

fn record_leaves<'a>(
    path: Vec<&'a str>,
    value: &'a Ordered,
    depth: usize,
    left: &mut usize,
    out: &mut Vec<(Vec<&'a str>, &'a Ordered)>,
) {
    if let Ordered::Object(fields) = value
        && !fields.is_empty()
        && depth <= RECORD_FLATTEN_DEPTH
        && fields.len() <= *left
    {
        *left -= fields.len();
        for (name, value) in fields {
            let mut path = path.clone();
            path.push(name);
            record_leaves(path, value, depth + 1, left, out);
        }
        return;
    }
    out.push((path, value));
}

const RECORD_FLATTEN_DEPTH: usize = 4;
const RECORD_FLATTEN_FIELDS: usize = 64;

fn render_record(value: &Ordered, format: &RecordTime) -> Option<RecordRow> {
    let Ordered::Object(fields) = value else {
        return None;
    };
    let find = |keys: &[&'static str]| {
        keys.iter().find_map(|&key| {
            fields
                .iter()
                .enumerate()
                .rev()
                .find(|(_, (name, _))| name == key)
                .map(|(index, (_, value))| (index, value))
        })
    };
    let usable_level = |v: &Ordered| v.as_str().is_some() || v.as_u64().is_some();
    let level = RECORD_LEVEL_KEYS
        .iter()
        .find_map(|&key| {
            fields
                .iter()
                .enumerate()
                .rev()
                .find(|(_, (name, _))| name == key)
                .filter(|(_, (_, value))| usable_level(value))
                .map(|(index, (_, value))| (index, value))
        })
        .or_else(|| find(RECORD_LEVEL_KEYS));
    let message = find(RECORD_MESSAGE_KEYS);
    if level.is_none() && message.is_none() {
        return None;
    }
    let time = find(RECORD_TIME_KEYS);
    let mut row = RecordRow {
        text: String::new(),
        parts: Vec::new(),
        severity: None,
    };
    if let Some((_, time)) = time {
        row.push(&record_time(time, format), RecordPart::Time);
    }
    let level_name = level.map(|(_, level)| record_level(level));
    if let Some(name) = &level_name {
        let name = record_text(name);
        row.push(&name, RecordPart::Level);
        row.text.extend(std::iter::repeat_n(
            ' ',
            5usize.saturating_sub(name.chars().count()),
        ));
    }
    let logger = message
        .and(find(RECORD_LOGGER_KEYS))
        .filter(|(_, logger)| logger.as_str().is_some_and(|name| !name.is_empty()));
    if let Some((_, logger)) = logger {
        row.push(
            &format!("{}:", record_text(logger.as_str().unwrap_or_default())),
            RecordPart::Logger,
        );
    }
    if let Some((_, message)) = message {
        match message.as_str() {
            Some(text) => row.push(&record_text(text), RecordPart::Message),
            None => row.push(&message.to_string(), RecordPart::Message),
        }
    }
    let used = [time, level, logger, message].map(|field| field.map(|(index, _)| index));
    let rest = || {
        fields
            .iter()
            .enumerate()
            .filter(|(index, _)| !used.contains(&Some(*index)))
            .map(|(_, field)| field)
    };
    if message.is_some() && rest().next().is_some() {
        row.push("›", RecordPart::Separator);
    }
    row.push_fields(rest());
    row.severity = level
        .filter(|(_, value)| usable_level(value))
        .and(level_name)
        .map(|name| crate::logfilter::parse_level(&name));
    Some(row)
}

fn record_key(key: &str) -> std::borrow::Cow<'_, str> {
    if key.contains(|c: char| c.is_whitespace() || matches!(c, '=' | '"')) {
        serde_json::Value::from(key).to_string().into()
    } else {
        record_text(key)
    }
}

fn record_text(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains(char::is_control) {
        serde_json::Value::from(text).to_string().into()
    } else {
        text.into()
    }
}

// Epoch numbers (zap seconds, pino milliseconds) become RFC 3339; strings
// are kept as the application wrote them. With a configured format, both
// use it when they hold a valid time.
fn record_time(time: &Ordered, format: &RecordTime) -> String {
    let Some(number) = time.as_f64() else {
        let Some(text) = time.as_str() else {
            return time.to_string();
        };
        if format.format.is_none() {
            return record_text(text).into_owned();
        }
        return text
            .parse()
            .ok()
            .and_then(|time| format.render(time))
            .unwrap_or_else(|| record_text(text).into_owned());
    };
    let micros = if number.abs() >= 1e11 {
        number * 1e3
    } else {
        number * 1e6
    };
    jiff::Timestamp::from_microsecond(micros.round() as i64).map_or_else(
        |_| time.to_string(),
        |time| format.render(time).unwrap_or_else(|| time.to_string()),
    )
}

// Level names in upper case; pino's numeric levels mapped to their names.
fn record_level(level: &Ordered) -> String {
    match level.as_u64() {
        Some(10) => "TRACE".into(),
        Some(20) => "DEBUG".into(),
        Some(30) => "INFO".into(),
        Some(40) => "WARN".into(),
        Some(50) => "ERROR".into(),
        Some(60) => "FATAL".into(),
        _ => level
            .as_str()
            .map_or_else(|| level.to_string(), str::to_ascii_uppercase),
    }
}

fn record_value(value: &Ordered) -> (String, RecordPart) {
    let kind = match value {
        Ordered::Object(_) | Ordered::Array(_) => RecordPart::Json,
        Ordered::Scalar(serde_json::Value::Bool(_)) => RecordPart::Bool,
        Ordered::Scalar(serde_json::Value::Number(_)) => RecordPart::Number,
        Ordered::Scalar(serde_json::Value::Null) => RecordPart::Null,
        Ordered::Scalar(_) => RecordPart::Quoted,
    };
    match value.as_str() {
        Some(text)
            if !text.is_empty()
                && !text.starts_with(['{', '['])
                && serde_json::from_str::<serde_json::Value>(text).is_err()
                && !text
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '=')) =>
        {
            (text.to_owned(), RecordPart::Text)
        }
        _ => (value.to_string(), kind),
    }
}

// A JSON value that keeps object fields in the order the application wrote
// them. `serde_json::Value` sorts them, and `preserve_order` would change key
// order everywhere sofka handles JSON.
enum Ordered {
    Object(Vec<(String, Ordered)>),
    Array(Vec<Ordered>),
    Scalar(serde_json::Value),
}

impl Ordered {
    fn scalar(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Scalar(value) => Some(value),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        self.scalar()?.as_str()
    }

    fn as_u64(&self) -> Option<u64> {
        self.scalar()?.as_u64()
    }

    fn as_f64(&self) -> Option<f64> {
        self.scalar()?.as_f64()
    }
}

impl std::fmt::Display for Ordered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&serde_json::to_string(self).map_err(|_| std::fmt::Error)?)
    }
}

impl serde::Serialize for Ordered {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self {
            Self::Object(fields) => {
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (key, value) in fields {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
            Self::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Self::Scalar(value) => value.serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Ordered {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = Ordered;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }

            fn visit_f64<E>(self, v: f64) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }

            fn visit_str<E>(self, v: &str) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }

            fn visit_unit<E>(self) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(serde_json::Value::Null))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Ordered, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Ordered::Array(items))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Ordered, A::Error> {
                let mut fields = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    fields.push(entry);
                }
                Ok(Ordered::Object(fields))
            }
        }
        deserializer.deserialize_any(Visit)
    }
}

fn pod_logs_title(pod: &str, container: Option<&str>) -> String {
    match container {
        Some(c) => format!("{pod}:{c} — logs"),
        None => format!("{pod} — logs"),
    }
}

fn rewrite_provider_title(title: &mut String, kind: &str, lookback: &str) {
    for prefix in [" — victorialogs (", " — loki ("] {
        if let Some(idx) = title.rfind(prefix) {
            title.truncate(idx);
            title.push_str(&format!(" — {kind} ({lookback})"));
            return;
        }
    }
    for prefix in ["victorialogs (", "loki ("] {
        if let Some(idx) = title.rfind(prefix) {
            title.truncate(idx);
            title.push_str(&format!("{kind} ({lookback})"));
            return;
        }
    }
}

pub(super) fn pod_log_source(obj: &DynamicObject) -> (LogSource, String) {
    let name = obj.metadata.name.clone().unwrap_or_default();
    let default = annotated_container(obj);
    let title = pod_logs_title(&name, default.as_deref());
    let source = LogSource::Pod {
        ns: obj.metadata.namespace.clone().unwrap_or_default(),
        name,
        uid: obj.metadata.uid.clone(),
        containers: container_names(obj),
        default,
        all_containers: false,
    };
    (source, title)
}

pub(super) fn display_height(line: &str, width: Option<std::num::NonZeroUsize>) -> usize {
    line.split('\n')
        .map(|part| match width {
            None => 1,
            Some(width) => crate::ui::wrapped_height(part, width.get()),
        })
        .sum()
}

impl LogsView {
    pub fn display_line(&self, i: usize) -> &str {
        self.line_meta
            .get(i)
            .and_then(|m| m.display(self.json))
            .unwrap_or(&self.view.lines[i])
    }

    pub fn record_severity(&self, i: usize) -> Option<crate::logfilter::Severity> {
        if self.json != JsonView::Record {
            return None;
        }
        let meta = self.line_meta.get(i)?;
        meta.record.as_ref()?;
        Some(
            meta.record_severity
                .unwrap_or_else(|| crate::logfilter::severity(&self.view.lines[i])),
        )
    }

    pub fn record_parts(&self, i: usize) -> Option<(usize, &[RecordSpan])> {
        if self.json != JsonView::Record {
            return None;
        }
        let meta = self.line_meta.get(i)?;
        let record = meta.record.as_ref()?;
        Some((
            record.len().checked_sub(meta.record_body_len)?,
            &meta.record_parts,
        ))
    }

    pub(super) fn toggle_json(&mut self) {
        self.set_json(self.json.next());
    }

    pub(super) fn set_json(&mut self, view: JsonView) {
        if self.json == view {
            return;
        }
        self.rerender(|logs| logs.json = view);
    }

    pub(super) fn set_record_time(&mut self, time: RecordTime) {
        if self.record_time == time {
            return;
        }
        self.rerender(|logs| {
            logs.record_time = time;
            for meta in &mut logs.line_meta {
                logs.json_budget += meta.clear_json();
            }
            logs.json_budget = logs.json_budget.min(JSON_CACHE_LIMIT);
        });
    }

    fn rerender(&mut self, change: impl FnOnce(&mut Self)) {
        let scroll = self.view.scroll;
        let shown = self
            .refresh_index(self.last_wrap_width)
            .first_at_row(scroll);
        change(self);
        self.prepare_json();
        self.view.revision = self.view.revision.wrapping_add(1);
        let width = self.last_wrap_width;
        self.viewport_rows = self.refresh_index(width).total_rows();
        if !self.follow {
            self.view.scroll = self
                .index
                .start_row(shown)
                .min(self.viewport_rows.saturating_sub(self.viewport_h));
        }
    }

    pub(super) fn prepare_json(&mut self) {
        if self.json == JsonView::Raw {
            return;
        }
        self.line_meta
            .resize_with(self.view.lines.len(), LogLineMeta::default);
        for (line, meta) in self.view.lines.iter().zip(self.line_meta.iter_mut()) {
            meta.format_json(line, &mut self.json_budget, &self.record_time);
        }
    }

    fn capture_paused_anchor(&mut self) -> Option<PausedAnchor> {
        let scroll = self.view.scroll;
        let index = self.refresh_index(self.last_wrap_width);
        if index.shown.is_empty() || scroll >= index.total_rows() {
            return None;
        }
        let shown = index.first_at_row(scroll);
        let entry = *index.shown.get(shown)?;
        let offset = scroll.saturating_sub(index.start_row(shown));
        match entry {
            Some(line) => Some(PausedAnchor::Line {
                index: line as usize,
                offset,
            }),
            None => {
                let ordinal = index.shown[..shown].iter().filter(|l| l.is_none()).count();
                Some(PausedAnchor::Marker { ordinal, offset })
            }
        }
    }

    fn restore_paused_anchor(&mut self, anchor: PausedAnchor) {
        let index = &self.index;
        let (shown, offset) = match anchor {
            PausedAnchor::Line {
                index: target,
                offset,
            } => {
                let shown = index
                    .shown
                    .iter()
                    .position(|entry| entry.is_some_and(|i| i as usize >= target))
                    .or_else(|| index.shown.len().checked_sub(1));
                let exact = shown.is_some_and(|s| index.shown[s] == Some(target as u32));
                (shown, if exact { offset } else { 0 })
            }
            PausedAnchor::Marker { ordinal, offset } => {
                let shown = index
                    .shown
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| entry.is_none())
                    .nth(ordinal)
                    .map(|(s, _)| s);
                (shown, offset)
            }
        };
        if let Some(shown) = shown {
            let clamped_offset = offset.min(index.height_at(shown).saturating_sub(1));
            self.view.scroll = index.start_row(shown) + clamped_offset;
        }
    }

    pub(super) fn push_lines<I>(&mut self, lines: I)
    where
        I: IntoIterator<Item = String>,
    {
        let mut anchor: Option<Option<PausedAnchor>> = None;
        let mut had_out_of_order = false;
        for raw_line in lines {
            let mut line = truncate_log_line(raw_line, MAX_LOG_LINE_BYTES);
            self.line_meta
                .resize_with(self.view.lines.len(), LogLineMeta::default);
            let mut meta =
                LogLineMeta::parse(&line, self.line_meta.back().and_then(|m| m.sort_time));
            if !self.timestamps
                && let Some((start, timestamp)) = &meta.timestamp
                && line.get(*start..start + timestamp.len()) == Some(timestamp.as_str())
            {
                line.replace_range(*start..start + timestamp.len(), "");
            }
            if self.json != JsonView::Raw {
                meta.format_json(&line, &mut self.json_budget, &self.record_time);
            }
            let index = if self
                .line_meta
                .back()
                .is_none_or(|m| m.sort_time <= meta.sort_time)
            {
                self.view.lines.len()
            } else {
                self.line_meta
                    .partition_point(|m| m.sort_time <= meta.sort_time)
            };
            if index < self.view.lines.len() {
                if !self.follow && anchor.is_none() {
                    anchor = Some(self.capture_paused_anchor());
                }
                if let Some(Some(PausedAnchor::Line {
                    index: anchor_idx, ..
                })) = &mut anchor
                    && index <= *anchor_idx
                {
                    *anchor_idx += 1;
                }
                for marker in &mut self.markers {
                    if *marker > self.line_offset + index {
                        *marker += 1;
                    }
                }
                self.shift_selection(index);
                self.view.revision = self.view.revision.wrapping_add(1);
                had_out_of_order = true;
            }
            self.raw_bytes = self.raw_bytes.saturating_add(line.len());
            self.line_meta.insert(index, meta);
            self.view.lines.insert(index, line);
        }
        if had_out_of_order && !self.follow {
            let width = self.last_wrap_width;
            self.viewport_rows = self.refresh_index(width).total_rows();
            if let Some(Some(anchor)) = anchor {
                self.restore_paused_anchor(anchor);
            }
        }
    }

    pub(super) fn toggle_timestamps(&mut self) {
        let anchor = if self.follow {
            None
        } else {
            let (scroll, height) = (self.view.scroll, self.viewport_h);
            let index = self.refresh_index(self.last_wrap_width);
            let row = scroll.min(index.total_rows().saturating_sub(height));
            let shown = index.first_at_row(row);
            index.shown.get(shown).map(|line| {
                let marker = index.shown[..shown].iter().filter(|l| l.is_none()).count();
                (*line, marker, row - index.start_row(shown))
            })
        };
        self.timestamps = !self.timestamps;
        for (line, meta) in self.view.lines.iter_mut().zip(&mut self.line_meta) {
            if let Some((start, timestamp)) = meta.timestamp.clone() {
                if self.timestamps {
                    if line.is_char_boundary(start) {
                        line.insert_str(start, &timestamp);
                        self.raw_bytes = self.raw_bytes.saturating_add(timestamp.len());
                    }
                } else if line.get(start..start + timestamp.len()) == Some(timestamp.as_str()) {
                    line.replace_range(start..start + timestamp.len(), "");
                    self.raw_bytes = self.raw_bytes.saturating_sub(timestamp.len());
                }
                let mut reformat = false;
                if let Some(pretty) = &mut meta.pretty {
                    if self.timestamps {
                        if pretty.is_char_boundary(start) {
                            pretty.insert_str(start, &timestamp);
                        } else {
                            reformat = true;
                        }
                    } else if pretty.get(start..start + timestamp.len()) == Some(timestamp.as_str())
                    {
                        pretty.replace_range(start..start + timestamp.len(), "");
                    } else {
                        reformat = true;
                    }
                }
                if let Some(record) = &mut meta.record {
                    let prefix_end = record.len().saturating_sub(meta.record_body_len);
                    if self.timestamps {
                        if start <= prefix_end && record.is_char_boundary(start) {
                            record.insert_str(start, &timestamp);
                        } else {
                            reformat = true;
                        }
                    } else if start + timestamp.len() <= prefix_end
                        && record.get(start..start + timestamp.len()) == Some(timestamp.as_str())
                    {
                        record.replace_range(start..start + timestamp.len(), "");
                    } else {
                        reformat = true;
                    }
                }
                if reformat {
                    self.json_budget = (self.json_budget + meta.clear_json()).min(JSON_CACHE_LIMIT);
                    if self.json != JsonView::Raw {
                        meta.format_json(line, &mut self.json_budget, &self.record_time);
                    }
                }
            }
        }
        self.view.revision = self.view.revision.wrapping_add(1);
        self.viewport_rows = self.refresh_index(self.last_wrap_width).total_rows();
        if !self.follow {
            let row = anchor.map_or(0, |(line, marker, offset)| {
                let index = &self.index;
                let shown = match line {
                    Some(line) => index
                        .shown
                        .iter()
                        .position(|entry| entry.is_some_and(|i| i >= line))
                        .or_else(|| index.shown.len().checked_sub(1)),
                    None => index
                        .shown
                        .iter()
                        .enumerate()
                        .filter(|(_, line)| line.is_none())
                        .nth(marker)
                        .map(|(i, _)| i),
                };
                shown.map_or(0, |shown| {
                    let offset = if index.shown[shown] == line {
                        offset.min(index.height_at(shown).saturating_sub(1))
                    } else {
                        0
                    };
                    index.start_row(shown) + offset
                })
            });
            self.view.scroll = row.min(self.viewport_rows.saturating_sub(self.viewport_h));
        }
    }
}

enum PausedAnchor {
    Line { index: usize, offset: usize },
    Marker { ordinal: usize, offset: usize },
}

impl App {
    pub fn apply_logs_config(&mut self, cfg: crate::config::LogsConfig) {
        if cfg.json_view != self.logs_cfg.json_view {
            self.logs.set_json(JsonView::from_config(&cfg.json_view));
        }
        self.logs.set_record_time(RecordTime::from_config(&cfg));
        self.logs_cfg = cfg;
    }

    pub(super) fn push_log_lines<I>(&mut self, lines: I)
    where
        I: IntoIterator<Item = String>,
    {
        self.logs.push_lines(lines.into_iter().map(|line| {
            if line.contains('\r') || line.contains('\t') {
                line.chars()
                    .filter_map(|c| match c {
                        '\r' => None,
                        '\t' => Some(' '),
                        c => Some(c),
                    })
                    .collect()
            } else {
                line
            }
        }));

        self.trim_log_buffer();
    }

    pub(super) fn log_buffer_cap(&self) -> usize {
        if self.logs.follow {
            self.logs_cfg.buffer.max(1)
        } else {
            MAX_LOG_LINES_PAUSED
        }
    }

    pub(super) fn trim_log_buffer(&mut self) {
        let cap = self.log_buffer_cap();
        self.logs.limit_markers(cap);
        let mut drop_count = self.logs.view.lines.len().saturating_sub(cap);
        let byte_cap = self.logs.byte_cap;
        if self.logs.raw_bytes > byte_cap {
            let mut remaining = self.logs.raw_bytes;
            for line in self.logs.view.lines.iter().take(drop_count) {
                remaining = remaining.saturating_sub(line.len());
            }
            let max_drop = self.logs.view.lines.len().saturating_sub(1);
            while remaining > byte_cap && drop_count < max_drop {
                remaining = remaining.saturating_sub(self.logs.view.lines[drop_count].len());
                drop_count += 1;
            }
        }
        self.logs.drain_front(drop_count);
    }

    pub(super) fn open_logs(&mut self) {
        if self.kind_plural == "pods" && !self.marked.is_empty() {
            let pods: Vec<_> = self
                .rows()
                .into_iter()
                .filter(|obj| self.marked.contains(&self.key_of(obj)) && self.in_row_focus(obj))
                .map(|obj| PodLogTarget {
                    ns: obj.metadata.namespace.clone().unwrap_or_default(),
                    name: obj.metadata.name.clone().unwrap_or_default(),
                    uid: obj.metadata.uid.clone(),
                    containers: container_names(obj),
                })
                .collect();
            if pods.is_empty() {
                self.flash_warn("no marked pods in the current view");
                return;
            }
            let title = format!("marked pods ({}) - logs", pods.len());
            self.launch_logs(LogSource::Pods(pods), title);
            return;
        }
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();

        match self.kind_plural.as_str() {
            "pods" => {
                let (source, title) = pod_log_source(obj);
                self.launch_logs(source, title);
            }
            "deployments" | "statefulsets" | "daemonsets" | "replicasets" | "jobs" => {
                match label_selector(obj, "matchLabels") {
                    Some(labels) => self.launch_logs(
                        LogSource::Selector { ns, labels },
                        format!("{}/{name} — logs (all pods)", trim_s(&self.kind_plural)),
                    ),
                    None => self.flash_warn("no pod selector for logs"),
                }
            }
            "services" => match label_selector(obj, "selector") {
                Some(labels) => self.launch_logs(
                    LogSource::Selector { ns, labels },
                    format!("svc/{name} — logs (all pods)"),
                ),
                None => self.flash_warn("service has no selector"),
            },
            _ => self.flash_warn("logs available for pods and workloads"),
        }
    }

    pub(super) fn open_provider_logs(&mut self) {
        if self.log_provider_invalid() {
            return;
        }
        if let Some(link) = self.active_log_link() {
            self.open_log_link(&link, None);
            return;
        }
        let label = format!(
            "{} ({})",
            self.provider_kind_label(),
            self.provider_lookback_label()
        );
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        use crate::providers::LogRequest;

        match self.kind_plural.as_str() {
            "pods" => {
                let multi_container = container_names(obj).len() > 1;
                self.launch_logs(
                    LogSource::Provider {
                        request: LogRequest::Pod {
                            ns,
                            pod: name.clone(),
                            container: None,
                            multi_container,
                        },
                    },
                    format!("{name} — {label}"),
                );
            }
            "deployments" | "statefulsets" | "daemonsets" | "replicasets" | "jobs" => {
                match label_selector(obj, "matchLabels") {
                    Some(labels) => self.launch_logs(
                        LogSource::Provider {
                            request: LogRequest::Selector { ns, labels },
                        },
                        format!("{}/{name} — {label}", trim_s(&self.kind_plural)),
                    ),
                    None => self.flash_warn("no pod selector for logs"),
                }
            }
            "services" => match label_selector(obj, "selector") {
                Some(labels) => self.launch_logs(
                    LogSource::Provider {
                        request: LogRequest::Selector { ns, labels },
                    },
                    format!("svc/{name} — {label}"),
                ),
                None => self.flash_warn("service has no selector"),
            },
            "namespaces" => self.launch_logs(
                LogSource::Provider {
                    request: LogRequest::Namespace { ns: name.clone() },
                },
                format!("ns/{name} — {label}"),
            ),
            _ => self.flash_warn("provider logs cover pods, workloads, services, and namespaces"),
        }
    }

    fn active_log_link(&self) -> Option<crate::providers::LogLink> {
        match &self.log_backend {
            LogBackendState::Link(link) => Some(link.clone()),
            LogBackendState::Unconfigured => {
                crate::providers::LogLink::detect(&self.cluster.cluster_name)
            }
            LogBackendState::Stream(_) | LogBackendState::Invalid => None,
        }
    }

    fn log_provider_invalid(&mut self) -> bool {
        let invalid = matches!(self.log_backend, LogBackendState::Invalid);
        if invalid {
            self.flash_warn("[providers.logs] is invalid, see :config");
        }
        invalid
    }

    fn open_log_link(
        &mut self,
        link: &crate::providers::LogLink,
        container: Option<(String, String, String)>,
    ) {
        let mut target = crate::providers::LinkTarget {
            context: self.cluster.context.clone(),
            cluster: self.cluster.cluster_name.clone(),
            ..Default::default()
        };
        if let Some((ns, pod, container)) = container {
            target.resource = "pods".into();
            target.namespace = ns;
            target.name = pod;
            target.container = Some(container);
        } else {
            let Some(obj) = self.selected_ref() else {
                return;
            };
            target.resource = self.kind_plural.clone();
            target.name = obj.metadata.name.clone().unwrap_or_default();
            target.namespace = if self.kind_plural == "namespaces" {
                target.name.clone()
            } else {
                obj.metadata.namespace.clone().unwrap_or_default()
            };
            target.selector =
                crate::providers::link_selector(&self.kind_plural, &obj.data).unwrap_or_default();
        }
        match link.url(&target) {
            Ok(url) => self.open_url(url),
            Err(e) => self.flash_warn(&e),
        }
    }

    fn open_url(&mut self, url: String) {
        let Some(safe_url) = prepare_browser_url(&url) else {
            self.flash_warn("refusing to open invalid log link URL");
            return;
        };
        #[cfg(test)]
        self.opened_links.push(safe_url);
        #[cfg(not(test))]
        {
            let claim = self.claim_status("opening logs in the browser…");
            let tx = self.tx.clone();
            let generation = self.generation;
            tokio::spawn(async move {
                let failure = format!("log link: {safe_url}");
                let (copied, osc52, success) = if open_in_browser_async(&safe_url).await {
                    (true, None, "opened logs in the browser".to_string())
                } else {
                    let clip_url = safe_url.clone();
                    let outcome = tokio::task::spawn_blocking(move || copy_to_clipboard(&clip_url))
                        .await
                        .unwrap_or_default();
                    if outcome.copied {
                        (
                            true,
                            outcome.osc52,
                            format!("no browser, copied log link: {safe_url}"),
                        )
                    } else {
                        (false, None, String::new())
                    }
                };
                let _ = tx
                    .send(Msg::ClipboardCopied {
                        generation,
                        claim,
                        copied,
                        osc52,
                        success,
                        failure,
                    })
                    .await;
            });
        }
    }

    pub(super) fn provider_kind_label(&self) -> &'static str {
        self.log_provider()
            .map_or("victorialogs", crate::providers::LogProvider::kind_label)
    }

    pub(super) fn retitle_provider_logs(&mut self, kind: &str, lookback: &str) {
        rewrite_provider_title(&mut self.logs.view.title, kind, lookback);
    }

    pub(super) fn provider_lookback_label(&self) -> String {
        self.log_provider()
            .map(|p| p.lookback_label.clone())
            .unwrap_or_else(|| crate::providers::DEFAULT_LOOKBACK.into())
    }

    pub(super) fn apply_provider_lookback(&mut self, input: &str) {
        let secs = match crate::providers::parse_lookback(input) {
            Ok(secs) => secs,
            Err(e) => {
                self.flash_warn(&format!("lookback: {e}"));
                return;
            }
        };
        let label = input.trim().to_string();
        let kind = self.provider_kind_label();
        match &mut self.log_backend {
            LogBackendState::Stream(provider) => provider.set_lookback(secs, label.clone()),
            state => {
                let mut provider = crate::providers::LogProvider::default();
                provider.set_lookback(secs, label.clone());
                *state = LogBackendState::Stream(Box::new(provider));
            }
        }

        self.retitle_provider_logs(kind, &label);
        self.flash = format!("lookback: {label}");
        self.flash_err = false;
        if !self.logs.stopped {
            self.retail_logs();
        }
    }

    pub(super) fn launch_provider_container_logs(
        &mut self,
        ns: String,
        pod: String,
        container: String,
    ) {
        if self.log_provider_invalid() {
            return;
        }
        if let Some(link) = self.active_log_link() {
            self.open_log_link(&link, Some((ns, pod, container)));
            return;
        }
        let title = format!(
            "{pod}:{container} — {} ({})",
            self.provider_kind_label(),
            self.provider_lookback_label()
        );
        self.launch_logs(
            LogSource::Provider {
                request: crate::providers::LogRequest::Pod {
                    ns,
                    pod,
                    container: Some(container),
                    multi_container: false,
                },
            },
            title,
        );
    }

    pub(super) fn launch_logs(&mut self, source: LogSource, title: String) {
        self.set_return_mode();
        self.logs.source = Some(source);
        self.logs.since_anchor = None;
        self.logs.view = Scrollable {
            title,
            lines: VecDeque::new(),
            ..Default::default()
        };
        self.logs.clear_lines();
        self.logs.follow = true;
        self.logs.set_filter(String::new());
        self.logs.warnings_only = false;
        self.logs.stopped = false;
        self.mode = Mode::Logs;
        self.restart_log_stream();
    }

    pub(super) fn retail_logs(&mut self) {
        if self.logs.source.is_none() {
            return;
        }
        self.logs.clear_lines();
        self.logs.view.scroll = 0;
        self.restart_log_stream();
    }

    pub(super) fn toggle_all_containers(&mut self) {
        let Some(LogSource::Pod {
            name,
            default: Some(default),
            all_containers,
            ..
        }) = &mut self.logs.source
        else {
            self.flash_warn("no default container to switch from");
            return;
        };
        *all_containers = !*all_containers;
        let shown = (!*all_containers).then_some(default.as_str());
        self.logs.view.title = pod_logs_title(name, shown);
        self.flash = match shown {
            Some(c) => format!("logs: container {c}"),
            None => "logs: all containers".into(),
        };
        self.flash_err = false;
        if !self.logs.stopped {
            self.retail_logs();
        }
    }

    pub(super) fn restart_log_stream(&mut self) {
        self.stop_log_stream();
        self.start_logs();
    }

    pub(super) fn stop_log_stream(&mut self) {
        self.log_gen += 1;
        self.log_flag.store(self.log_gen, Ordering::SeqCst);
        for t in self.log_tasks.drain(..) {
            t.abort();
        }
    }

    pub(super) fn start_logs(&mut self) {
        match self.logs.source.clone() {
            Some(LogSource::Pods(pods)) => {
                for PodLogTarget {
                    ns,
                    name,
                    uid,
                    containers,
                } in pods
                {
                    let instance = || match &uid {
                        Some(uid) => log_follow::Instance::Only(uid.clone()),
                        None => log_follow::Instance::Named(None),
                    };
                    if containers.is_empty() {
                        let prefix = format!("[{ns}/{name}] ");
                        self.spawn_one_log(ns, name, instance(), None, prefix, false);
                    } else {
                        for c in containers {
                            let prefix = format!("[{ns}/{name}:{c}] ");
                            self.spawn_one_log(
                                ns.clone(),
                                name.clone(),
                                instance(),
                                Some(c),
                                prefix,
                                false,
                            );
                        }
                    }
                }
            }
            Some(LogSource::Pod {
                ns,
                name,
                uid,
                containers,
                default,
                all_containers,
            }) => {
                let containers = match default {
                    Some(c) if !all_containers => vec![c],
                    _ => containers,
                };
                if containers.is_empty() {
                    let instance = log_follow::Instance::Named(uid);
                    self.spawn_one_log(ns, name, instance, None, String::new(), false);
                } else {
                    let multi = containers.len() > 1;
                    for c in containers {
                        let prefix = if multi {
                            format!("[{c}] ")
                        } else {
                            String::new()
                        };
                        self.spawn_one_log(
                            ns.clone(),
                            name.clone(),
                            log_follow::Instance::Named(uid.clone()),
                            Some(c),
                            prefix,
                            false,
                        );
                    }
                }
            }
            Some(LogSource::Selector { ns, labels }) => self.spawn_selector_logs(ns, labels),
            Some(LogSource::Single {
                ns,
                pod,
                container,
                previous,
            }) => self.spawn_one_log(
                ns,
                pod,
                log_follow::Instance::Named(None),
                container,
                String::new(),
                previous,
            ),
            Some(LogSource::Provider { request }) => self.spawn_provider_logs(request),
            None => {}
        }
    }

    pub(super) fn spawn_provider_logs(&mut self, request: crate::providers::LogRequest) {
        let provider = self.log_provider().cloned().unwrap_or_default();
        let client = self.cluster.client.clone();
        let bearer_auth = self.cluster.bearer_auth();
        let tx = self.tx.clone();
        let genr = self.log_gen;
        let flag = self.log_flag.clone();
        let view_gen = self.generation;
        let handle = tokio::spawn(async move {
            let mut provider = provider;
            let mut info: Vec<String> = Vec::new();
            let mut resolved = false;

            if provider.needs_discovery() {
                match crate::providers::discover(client.clone(), &provider).await {
                    Ok(p) => {
                        info.push(format!(
                            "[provider] using {}: {}",
                            p.kind_label(),
                            p.location()
                        ));
                        provider = p;
                        resolved = true;
                    }
                    Err(e) => {
                        let mut lines = vec![format!("[error] {e}")];
                        let _ = send_log_batch(&tx, genr, &mut lines).await;
                        return;
                    }
                }
            }

            if provider.needs_field_detection() {
                match provider.detect_fields(&bearer_auth).await {
                    Ok(Some(p)) => {
                        if p.field_names() != provider.field_names() {
                            info.push(format!(
                                "[provider] detected log fields: {}",
                                p.field_names()
                            ));
                        }
                        provider = p;
                        resolved = true;
                    }
                    Ok(None) => info.push(format!(
                        "[provider] no known log field convention found — using {} (set [providers.logs.fields] if logs are missing)",
                        provider.field_names()
                    )),
                    Err(crate::providers::DetectFieldsError::Auth(e)) => {
                        let mut lines = vec![format!("[error] {e}")];
                        let _ = send_log_batch(&tx, genr, &mut lines).await;
                        return;
                    }
                    Err(crate::providers::DetectFieldsError::Other(e)) => info.push(format!(
                        "[provider] field detection failed: {e} — using {}",
                        provider.field_names()
                    )),
                }
            }

            if resolved {
                let _ = tx
                    .send(Msg::LogProviderDiscovered {
                        generation: view_gen,
                        provider: Box::new(provider.clone()),
                    })
                    .await;
            }
            if !info.is_empty() && !send_log_batch(&tx, genr, &mut info).await {
                return;
            }
            provider_log_task(provider, bearer_auth, request, client, tx, genr, flag).await;
        });
        self.log_tasks.push(handle);
    }

    pub(super) fn spawn_one_log(
        &mut self,
        ns: String,
        pod: String,
        instance: log_follow::Instance,
        container: Option<String>,
        prefix: String,
        previous: bool,
    ) {
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.log_gen;
        let flag = self.log_flag.clone();
        let (tail, since) = self.log_tail_and_since();
        // The API applies the tail limit within the lookback window.
        // Previous-container logs open with their full history so an older
        // crash isn't hidden behind a default `since`, while an explicit
        // lookback or tail choice (`T`, `0`–`5`) is respected.
        let (tail_lines, since_seconds) = if previous && self.logs.since_anchor.is_none() {
            (None, None)
        } else {
            (Some(tail), since)
        };
        let stream = log_follow::LogStream {
            api: Api::namespaced(client, &ns),
            pod,
            instance,
            params: LogParams {
                follow: !previous,
                previous,
                container,
                timestamps: true,
                tail_lines,
                since_seconds,
                ..Default::default()
            },
            prefix,
            tx,
            generation: genr,
            flag,
            wake: self.log_wake.subscribe(),
        };
        self.log_tasks.push(tokio::spawn(stream.run()));
    }

    pub(super) fn log_tail_and_since(&self) -> (i64, Option<i64>) {
        let tail = self.logs_cfg.tail.max(1);
        let since = match self.logs.since_anchor {
            Some(LogLookback::Tail) => None,
            Some(LogLookback::Since(secs)) => Some(secs),
            None => self
                .logs_cfg
                .since
                .as_deref()
                .and_then(|s| crate::providers::parse_lookback(s).ok()),
        };
        (tail, since)
    }

    pub(super) fn apply_log_lookback(&mut self, input: &str) {
        if self.provider_logs_active() {
            self.apply_provider_lookback(input);
            return;
        }
        let input = input.trim();
        let lookback = if input == "tail" {
            LogLookback::Tail
        } else {
            match crate::providers::parse_lookback(input) {
                Ok(secs) => LogLookback::Since(secs),
                Err(error) => {
                    self.flash_warn(&format!("lookback: {error}; use s/m/h/d/w or tail"));
                    return;
                }
            }
        };
        self.set_log_lookback(lookback, input);
    }

    pub(super) fn apply_log_anchor(&mut self, key: char) {
        let (lookback, label) = match key {
            '0' => (LogLookback::Tail, "tail"),
            '1' => (LogLookback::Since(60), "1m"),
            '2' => (LogLookback::Since(300), "5m"),
            '3' => (LogLookback::Since(900), "15m"),
            '4' => (LogLookback::Since(1800), "30m"),
            '5' => (LogLookback::Since(3600), "1h"),
            _ => return,
        };
        if self.provider_logs_active() {
            let label = if lookback == LogLookback::Tail {
                crate::providers::DEFAULT_LOOKBACK
            } else {
                label
            };
            self.apply_provider_lookback(label);
            return;
        }
        self.set_log_lookback(lookback, label);
    }

    fn set_log_lookback(&mut self, lookback: LogLookback, label: &str) {
        self.logs.since_anchor = Some(lookback);
        self.flash = match lookback {
            LogLookback::Tail => format!("showing tail ({} lines)", self.logs_cfg.tail.max(1)),
            LogLookback::Since(_) => format!("showing last {label}"),
        };
        self.flash_err = false;
        if !self.logs.stopped {
            self.retail_logs();
        }
    }

    pub(super) fn spawn_selector_logs(&mut self, ns: String, labels: String) {
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.log_gen;
        let flag = self.log_flag.clone();
        let (tail, since) = self.log_tail_and_since();
        let follow = log_follow::SelectorLogs {
            client,
            ns,
            labels,
            tail: tail.min(100),
            since,
            tx,
            generation: genr,
            flag,
            wake: self.log_wake.subscribe(),
        };
        self.log_tasks.push(tokio::spawn(follow.run()));
    }
}

async fn provider_log_task(
    provider: crate::providers::LogProvider,
    bearer_auth: crate::legacy_tls::KubeBearerAuth,
    request: crate::providers::LogRequest,
    client: Client,
    tx: Sender<Msg>,
    generation: u64,
    flag: Arc<AtomicU64>,
) {
    use crate::providers::{LogRequest, LogScope, Prefix};

    let (scope, prefix) = match request {
        LogRequest::Pod {
            ns,
            pod,
            container,
            multi_container,
        } => {
            let prefix = if container.is_none() && multi_container {
                Prefix::Container
            } else {
                Prefix::None
            };
            (LogScope::Pod { ns, pod, container }, prefix)
        }
        LogRequest::Namespace { ns } => (LogScope::Namespace { ns }, Prefix::PodContainer),
        LogRequest::Selector { ns, labels } => {
            let api: Api<Pod> = if ns.is_empty() {
                Api::all(client)
            } else {
                Api::namespaced(client, &ns)
            };
            let pods = match api.list(&ListParams::default().labels(&labels)).await {
                Ok(list) => list,
                Err(e) => {
                    let mut lines = vec![format!("[error] listing pods: {e}")];
                    let _ = send_log_batch(&tx, generation, &mut lines).await;
                    return;
                }
            };
            let names: Vec<String> = pods
                .items
                .iter()
                .filter_map(|p| p.metadata.name.clone())
                .collect();
            if names.is_empty() {
                let mut lines = vec!["(no matching pods)".to_string()];
                let _ = send_log_batch(&tx, generation, &mut lines).await;
                return;
            }
            (LogScope::Pods { ns, pods: names }, Prefix::PodContainer)
        }
    };

    if flag.load(Ordering::SeqCst) != generation {
        return;
    }

    let mut backfill_max: i128 = i128::MIN;
    match provider.query(&scope, &bearer_auth).await {
        Ok(entries) => {
            let mut lines: Vec<String> = Vec::new();
            for e in &entries {
                if let Some(n) = e.nanos {
                    backfill_max = backfill_max.max(n);
                }
                lines.extend(e.lines(prefix, true));
            }
            if lines.is_empty() {
                lines.push(format!("(no logs in the last {})", provider.lookback_label));
            }
            if !send_log_batch(&tx, generation, &mut lines).await {
                return;
            }
        }
        Err(e) => {
            let mut lines = vec![format!("[error] {e}")];
            let _ = send_log_batch(&tx, generation, &mut lines).await;
            return;
        }
    }

    if flag.load(Ordering::SeqCst) != generation {
        return;
    }

    let backfill_since = (backfill_max != i128::MIN).then_some(backfill_max);
    let mut tail = match provider
        .tail_from(&scope, backfill_since, true, &bearer_auth)
        .await
    {
        Ok(t) => t,
        Err(e) => {
            let mut lines = vec![format!("[error] live tail unavailable: {e}")];
            let _ = send_log_batch(&tx, generation, &mut lines).await;
            return;
        }
    };

    use tokio::time::MissedTickBehavior;
    let mut batch: Vec<String> = Vec::with_capacity(LOG_BATCH_LINES);
    let mut flush = tokio::time::interval(Duration::from_millis(LOG_BATCH_MS));
    flush.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        if flag.load(Ordering::SeqCst) != generation {
            return;
        }
        tokio::select! {
            next = tail.next_entry() => match next {
                Ok(Some(e)) => {
                    if e.nanos.is_none_or(|n| n > backfill_max) {
                        batch.extend(e.lines(prefix, true));
                    }
                    if batch.len() >= LOG_BATCH_LINES
                        && !send_log_batch(&tx, generation, &mut batch).await
                    {
                        return;
                    }
                }
                Ok(None) => {
                    batch.push("[provider] log stream ended".to_string());
                    let _ = send_log_batch(&tx, generation, &mut batch).await;
                    return;
                }
                Err(e) => {
                    batch.push(format!("[error] {e}"));
                    let _ = send_log_batch(&tx, generation, &mut batch).await;
                    return;
                }
            },
            _ = flush.tick(), if !batch.is_empty() => {
                if !send_log_batch(&tx, generation, &mut batch).await {
                    return;
                }
            }
        }
    }
}
