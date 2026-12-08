use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

mod document;
mod key_migration;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PluginMergeControls {
    plugins_merge: PluginMergeMode,
    plugins_remove: Vec<String>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum PluginMergeMode {
    #[default]
    Replace,
    Name,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub default_namespace: Option<String>,
    pub prefer_context_namespace: bool,
    pub default_resource: Option<String>,
    pub readonly: bool,
    pub experimental: Experimental,
    pub hide_header: bool,
    pub compact_mode: bool,
    pub detail_wrap: bool,
    pub rbac_rule_list: bool,
    pub aliases: HashMap<String, String>,
    pub favorite_namespaces: Vec<String>,
    pub plugins: Vec<Plugin>,
    #[serde(flatten)]
    pub plugin_merge: PluginMergeControls,
    pub bookmarks: Vec<Bookmark>,
    pub workspaces: Vec<Workspace>,
    pub guardrails: Vec<Guardrail>,
    pub views: HashMap<String, ViewConfig>,
    pub node_roles: NodeRoles,
    pub skin: Skin,
    pub context_badge: ContextBadgeConfig,
    pub providers: Providers,
    pub thresholds: Thresholds,
    pub debug: DebugConfig,
    pub bundle: BundleConfig,
    pub pvc_explore: PvcExploreConfig,
    pub logs: LogsConfig,
    pub fleet: FleetConfig,
    pub forwards: Vec<Forward>,
    pub mouse: Option<bool>,
    pub mouse_scroll_lines: Option<u16>,
    pub terminal_title: Option<bool>,
    pub remember_sort: Option<bool>,
    pub update_check: Option<bool>,
    pub save_dir: Option<String>,
    pub notify: NotifyConfig,
    pub keys: KeysConfig,
    pub logging: LoggingConfig,
    pub journal: JournalConfig,
    pub preview: PreviewConfig,
}

impl Config {
    pub fn validation_warnings(&self) -> Vec<String> {
        plugin_warnings(&self.plugins)
            .into_iter()
            .chain(bookmark_warnings(&self.bookmarks))
            .chain(workspace_warnings(&self.workspaces))
            .chain(guardrail_warnings(&self.guardrails))
            .chain(forward_warnings(&self.forwards))
            .chain(notify_warnings(&self.notify))
            .chain(pvc_explore_warnings(&self.pvc_explore))
            .chain(logs_warnings(&self.logs))
            .chain(preview_warnings(&self.preview))
            .collect()
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct NodeRoles {
    pub label_prefixes: Vec<String>,
    pub label_keys: Vec<String>,
}

impl NodeRoles {
    pub fn compile(&self) -> (Self, Vec<String>) {
        let mut sources = self.clone();
        let mut warnings = Vec::new();
        sources.label_prefixes.retain(|prefix| {
            if prefix.is_empty() {
                warnings.push("node_roles.label_prefixes: empty prefix ignored".into());
                false
            } else {
                true
            }
        });
        sources.label_prefixes.sort();
        sources.label_prefixes.dedup();
        sources.label_keys.sort();
        sources.label_keys.dedup();
        (sources, warnings)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Experimental {
    pub native_describe: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    pub bell: bool,
    pub desktop: String,
    pub command: Vec<String>,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            bell: true,
            desktop: "osc777".into(),
            command: Vec::new(),
        }
    }
}

pub fn notify_warnings(cfg: &NotifyConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    match cfg.desktop.as_str() {
        "osc9" | "osc777" | "both" | "off" => {}
        other => warnings.push(format!(
            "notify: desktop '{other}' is not osc777/osc9/both/off; using osc777"
        )),
    }
    if cfg.command.first().is_some_and(|exe| exe.trim().is_empty()) {
        warnings.push("notify: command has an empty executable; ignored".into());
    }
    warnings
}

#[derive(Debug, Clone, Deserialize)]
#[serde(transparent)]
pub struct KeysConfig(pub toml::Value);

impl Default for KeysConfig {
    fn default() -> Self {
        Self(toml::Value::Table(toml::Table::new()))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Forward {
    pub name: String,
    pub target: String,
    pub namespace: String,
    pub ports: String,
    pub autostart: bool,
    pub contexts: Vec<String>,
}

impl Forward {
    pub fn matches_context(&self, context: &str) -> bool {
        self.contexts.is_empty() || self.contexts.iter().any(|c| c == context)
    }
}

pub fn forward_warnings(forwards: &[Forward]) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for f in forwards {
        let label = if f.name.is_empty() {
            "<unnamed>"
        } else {
            &f.name
        };
        if f.name.trim().is_empty() {
            warnings.push("forwards: entry with empty name".to_string());
        } else if !seen.insert(f.name.clone()) {
            warnings.push(format!("forwards.{label}: duplicate name"));
        }
        if f.target.trim().is_empty() {
            warnings.push(format!("forwards.{label}: empty target"));
        }
        let parts: Vec<&str> = f.ports.split(':').collect();
        let valid_ports = !f.ports.is_empty()
            && parts.len() <= 2
            && parts.iter().all(|p| {
                !p.is_empty()
                    && p.bytes().all(|b| b.is_ascii_digit())
                    && p.parse::<u16>().is_ok_and(|port| port >= 1)
            });
        if !valid_ports {
            warnings.push(format!(
                "forwards.{label}: ports '{}' is not LOCAL:REMOTE (e.g. 8080:80)",
                f.ports
            ));
        }
    }
    warnings
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FleetConfig {
    pub contexts: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LogsConfig {
    pub tail: i64,
    pub buffer: usize,
    pub since: Option<String>,
    pub fullscreen: bool,
    pub json_view: String,
    pub record_time_format: Option<String>,
    pub record_time_zone: String,
}

impl Default for LogsConfig {
    fn default() -> Self {
        Self {
            tail: 300,
            buffer: 5000,
            since: None,
            fullscreen: false,
            json_view: "raw".into(),
            record_time_format: None,
            record_time_zone: "utc".into(),
        }
    }
}

pub const JSON_VIEWS: &[&str] = &["raw", "record", "pretty"];

pub fn check_record_time_format(format: &str) -> Result<(), jiff::Error> {
    let sample = jiff::Timestamp::UNIX_EPOCH.to_zoned_datetime(jiff::tz::TimeZone::UTC);
    jiff::fmt::strtime::format(format, &sample).map(drop)
}

pub const RECORD_TIME_ZONES: &[&str] = &["utc", "local"];

pub fn logs_warnings(cfg: &LogsConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    if !JSON_VIEWS.contains(&cfg.json_view.as_str()) {
        warnings.push(format!(
            "logs: json_view {:?} is not one of raw, record, pretty; using raw",
            cfg.json_view
        ));
    }
    if let Some(format) = &cfg.record_time_format
        && let Err(err) = check_record_time_format(format)
    {
        warnings.push(format!(
            "logs: record_time_format {format:?} is invalid ({err}); using RFC 3339"
        ));
    }
    if !RECORD_TIME_ZONES.contains(&cfg.record_time_zone.as_str()) {
        warnings.push(format!(
            "logs: record_time_zone {:?} is not one of utc, local; using utc",
            cfg.record_time_zone
        ));
    }
    warnings
}

pub const PREVIEW_PERCENT_MIN: u16 = 20;
pub const PREVIEW_PERCENT_MAX: u16 = 70;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewLayout {
    #[default]
    Right,
    Bottom,
}

impl PreviewLayout {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Right => "right",
            Self::Bottom => "bottom",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewMode {
    #[default]
    Yaml,
    Describe,
    Events,
    Explain,
}

impl PreviewMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yaml => "yaml",
            Self::Describe => "describe",
            Self::Events => "events",
            Self::Explain => "explain",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Yaml => "YAML",
            Self::Describe => "Describe",
            Self::Events => "Events",
            Self::Explain => "Explain",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Yaml => Self::Describe,
            Self::Describe => Self::Events,
            Self::Events => Self::Explain,
            Self::Explain => Self::Yaml,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PreviewConfig {
    pub enabled: bool,
    pub layout: PreviewLayout,
    pub mode: PreviewMode,
    pub min_width: u16,
    pub percent: u16,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            layout: PreviewLayout::Right,
            mode: PreviewMode::Yaml,
            min_width: 120,
            percent: 45,
        }
    }
}

impl PreviewConfig {
    pub fn effective_percent(&self) -> u16 {
        self.percent.clamp(PREVIEW_PERCENT_MIN, PREVIEW_PERCENT_MAX)
    }
}

pub fn preview_warnings(cfg: &PreviewConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    if !(PREVIEW_PERCENT_MIN..=PREVIEW_PERCENT_MAX).contains(&cfg.percent) {
        let clamped = cfg.effective_percent();
        warnings.push(format!(
            "preview: percent {} is outside {PREVIEW_PERCENT_MIN}..={PREVIEW_PERCENT_MAX}; clamped to {clamped}",
            cfg.percent
        ));
    }
    warnings
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct JournalConfig {
    pub enabled: bool,
    pub file: Option<PathBuf>,
    pub max_size_mb: u64,
}

impl Default for JournalConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            file: None,
            max_size_mb: 8,
        }
    }
}

impl JournalConfig {
    pub fn path(&self) -> PathBuf {
        self.file
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| crate::diagnostics::state_dir().join("journal.jsonl"))
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_size_mb.saturating_mul(1024 * 1024).max(64 * 1024)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
    pub file: Option<PathBuf>,
    pub max_size_mb: u64,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "off".into(),
            file: None,
            max_size_mb: 8,
        }
    }
}

impl LoggingConfig {
    pub fn path(&self) -> PathBuf {
        self.file
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(crate::diagnostics::default_log_path)
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_size_mb.saturating_mul(1024 * 1024).max(64 * 1024)
    }
}

pub fn logging_warnings(cfg: &LoggingConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    if crate::applog::Level::parse(&cfg.level).is_none() {
        warnings.push(format!(
            "logging: level '{}' is not off/error/warn/info/debug/trace; logging disabled",
            cfg.level
        ));
    }
    if cfg.file.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
        warnings.push("logging: file is empty; using the default log path".into());
    }
    warnings
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BundleConfig {
    pub anonymize: bool,
    pub log_lines: i64,
    pub max_pods: usize,
}

impl Default for BundleConfig {
    fn default() -> Self {
        Self {
            anonymize: false,
            log_lines: 200,
            max_pods: 3,
        }
    }
}

pub const PVC_DEFAULT_TTL_SECS: u64 = 1_800;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PvcExploreConfig {
    pub image: String,
    pub ttl: String,
    // Helper container resources as Kubernetes quantities. An empty value is
    // left off the pod. Limits are set explicitly, and equal to the requests
    // by default, because a namespace LimitRange would otherwise default them
    // and may reject the pod for exceeding its `maxLimitRequestRatio`.
    pub cpu_request: String,
    pub cpu_limit: String,
    pub memory_request: String,
    pub memory_limit: String,
}

impl Default for PvcExploreConfig {
    fn default() -> Self {
        Self {
            image: "busybox:1.37".into(),
            ttl: "30m".into(),
            cpu_request: "100m".into(),
            cpu_limit: "100m".into(),
            memory_request: "128Mi".into(),
            memory_limit: "128Mi".into(),
        }
    }
}

impl PvcExploreConfig {
    fn quantities(&self) -> [(&'static str, &'static str, &'static str, &str); 4] {
        [
            ("cpu_request", "requests", "cpu", &self.cpu_request),
            ("cpu_limit", "limits", "cpu", &self.cpu_limit),
            ("memory_request", "requests", "memory", &self.memory_request),
            ("memory_limit", "limits", "memory", &self.memory_limit),
        ]
    }

    pub fn resources(&self) -> serde_json::Value {
        let mut out = serde_json::json!({});
        for (_, section, key, value) in self.quantities() {
            let value = value.trim();
            if resource_quantity(value).is_some() {
                out[section][key] = serde_json::json!(value);
            }
        }
        out
    }
}

fn resource_quantity(s: &str) -> Option<f64> {
    static SYNTAX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(\d+(\.\d*)?|\.\d+)([KMGTPE]i|[numkMGTPE]|[eE][+-]?\d+)?$").unwrap()
    });
    SYNTAX
        .is_match(s)
        .then(|| crate::views::parse_quantity(s))
        .flatten()
        .filter(|n| n.is_finite() && *n > 0.0)
}

pub fn pvc_explore_warnings(cfg: &PvcExploreConfig) -> Vec<String> {
    let mut out = Vec::new();
    for (field, _, _, value) in cfg.quantities() {
        let value = value.trim();
        if !value.is_empty() && resource_quantity(value).is_none() {
            out.push(format!(
                "pvc_explore: {field} {value:?} is not a positive quantity; leaving it unset"
            ));
        }
    }
    for (key, request, limit) in [
        ("cpu", &cfg.cpu_request, &cfg.cpu_limit),
        ("memory", &cfg.memory_request, &cfg.memory_limit),
    ] {
        let parse = |v: &str| resource_quantity(v.trim());
        if let (Some(r), Some(l)) = (parse(request), parse(limit))
            && r > l
        {
            out.push(format!(
                "pvc_explore: {key}_request {request:?} is above {key}_limit {limit:?}; \
                 the API server will reject the helper pod"
            ));
        }
    }
    if cfg.image.trim().is_empty() {
        out.push("pvc_explore: image is empty — helper pods cannot be created".into());
    }
    match crate::providers::parse_lookback(&cfg.ttl) {
        Err(e) => out.push(format!("pvc_explore: ttl: {e}; using 30m")),
        Ok(secs) if secs <= 0 => {
            out.push(format!(
                "pvc_explore: ttl {:?} must be positive; using 30m",
                cfg.ttl
            ));
        }
        Ok(_) => {}
    }
    out
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DebugConfig {
    pub image: String,
    pub command: Vec<String>,
    pub profile: Option<String>,
    pub node_image: String,
    pub node_namespace: String,
    pub node_profile: Option<String>,
}

impl Default for DebugConfig {
    fn default() -> Self {
        Self {
            image: "busybox:latest".into(),
            command: Vec::new(),
            profile: None,
            node_image: "busybox:latest".into(),
            node_namespace: "default".into(),
            node_profile: None,
        }
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    #[serde(flatten)]
    pub defaults: ThresholdSet,
    pub resources: HashMap<String, ThresholdSet>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct ThresholdSet {
    pub restarts: Option<CountBand>,
    pub cpu: Option<QuantityBand>,
    pub memory: Option<QuantityBand>,
    pub utilization: Option<CountBand>,
}

#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(default)]
pub struct CountBand {
    pub warn: Option<i64>,
    pub critical: Option<i64>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct QuantityBand {
    pub warn: Option<String>,
    pub critical: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Providers {
    pub logs: Option<LogProviderConfig>,
    pub metrics: Option<MetricsProviderConfig>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct MetricsProviderConfig {
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    pub auth: Option<String>,
    pub window: Option<String>,
    pub step: Option<String>,
    pub headroom: Option<u32>,
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct LogProviderConfig {
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    pub auth: Option<String>,
    pub lookback: Option<String>,
    pub limit: Option<usize>,
    pub headers: HashMap<String, String>,
    pub fields: LogProviderFields,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct LogProviderFields {
    pub namespace: Option<String>,
    pub pod: Option<String>,
    pub container: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct ViewConfig {
    pub sort: Option<String>,
    pub replace: bool,
    pub pin: Option<Vec<String>>,
    pub node: Option<String>,
    pub drill: Option<DrillConfig>,
    pub refs: Vec<RefConfig>,
    pub children: Vec<String>,
    pub columns: Vec<ViewColumnConfig>,
    #[serde(flatten)]
    pub unknown_fields: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct RefConfig {
    pub path: String,
    pub kind: String,
    pub kind_path: Option<String>,
    pub kinds: Vec<String>,
    pub group_path: Option<String>,
    pub group: Option<String>,
    pub relation: Option<String>,
    pub reverse: Option<String>,
    pub namespace_path: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct DrillConfig {
    pub kind: String,
    pub labels: Option<String>,
    pub fields: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ColumnPaths {
    Single(String),
    Multiple(Vec<String>),
    Invalid(serde::de::IgnoredAny),
}

impl ColumnPaths {
    pub fn as_slice(&self) -> Option<&[String]> {
        match self {
            Self::Single(path) => Some(std::slice::from_ref(path)),
            Self::Multiple(paths) => Some(paths),
            Self::Invalid(_) => None,
        }
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct ViewColumnConfig {
    pub metric: Option<String>,
    pub builtin: Option<String>,
    pub name: String,
    pub path: Option<ColumnPaths>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub format: Option<String>,
    pub regex: Option<String>,
    pub wide: bool,
    pub width: Option<u16>,
    pub align: Option<String>,
    pub default: Option<String>,
    #[serde(flatten)]
    pub unknown_fields: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Skin {
    pub name: Option<String>,
    pub colors: HashMap<String, String>,
    pub background: bool,
    pub cursor: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct ContextBadgeConfig {
    pub label: Option<String>,
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextBadge {
    pub label: String,
    pub color: Option<String>,
}

impl ContextBadgeConfig {
    pub fn compile(&self) -> (Option<ContextBadge>, Vec<String>) {
        let mut warnings = Vec::new();
        let label = self
            .label
            .as_deref()
            .map(crate::text::one_line)
            .filter(|l| !l.is_empty());
        let color = self.color.as_deref().map(|c| c.trim().to_ascii_lowercase());
        let Some(label) = label else {
            if self.label.is_some() {
                warnings.push("context_badge: label is empty; no badge shown".into());
            } else if color.is_some() {
                warnings.push("context_badge: color needs a label; no badge shown".into());
            }
            return (None, warnings);
        };
        let color = color.filter(|name| {
            let known = crate::theme::swatch_names().contains(&name.as_str());
            if !known {
                warnings.push(format!(
                    "context_badge.color: unknown color '{name}' (known: {}); label shown uncolored",
                    crate::theme::swatch_names().join(", ")
                ));
            }
            known
        });
        (Some(ContextBadge { label, color }), warnings)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Plugin {
    #[serde(flatten)]
    pub(crate) unknown_fields: std::collections::BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub key: String,
    pub palette: Option<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    pub install: Option<String>,
    #[serde(default)]
    pub inputs: std::collections::BTreeMap<String, crate::plugins::Input>,
    pub prompt: Option<String>,
    pub target: Option<String>,
    #[serde(default)]
    pub network_load: bool,
    pub port_forward: Option<String>,
    #[serde(skip)]
    pub package_dir: Option<PathBuf>,
    #[serde(skip)]
    pub bundled: bool,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub mutating: Option<bool>,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub dangerous: bool,
    #[serde(default)]
    pub shell: bool,
    pub output: Option<String>,
    pub timeout: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Bookmark {
    pub key: Option<String>,
    pub name: String,
    pub resource: String,
    pub namespace: Option<String>,
    pub context: Option<String>,
    pub filter: Option<String>,
    pub sort: Option<String>,
    pub view: Option<String>,
    pub layout: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Workspace {
    pub key: Option<String>,
    pub name: String,
    pub context: Option<String>,
    pub views: Vec<WorkspaceView>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WorkspaceView {
    pub name: String,
    pub resource: String,
    pub namespace: Option<String>,
    pub filter: Option<String>,
    pub sort: Option<String>,
    pub view: Option<String>,
}

impl WorkspaceView {
    pub fn as_bookmark(&self) -> Bookmark {
        Bookmark {
            key: None,
            name: self.name.clone(),
            resource: self.resource.clone(),
            namespace: self.namespace.clone(),
            context: None,
            filter: self.filter.clone(),
            sort: self.sort.clone(),
            view: self.view.clone(),
            layout: None,
        }
    }
}

pub fn workspace_warnings(workspaces: &[Workspace]) -> Vec<String> {
    let mut warns = Vec::new();
    for w in workspaces {
        let label = if w.name.is_empty() {
            "<unnamed>"
        } else {
            &w.name
        };
        if w.name.trim().is_empty() {
            warns.push("workspace: missing `name`".into());
        }
        if let Some(k) = &w.key
            && let Err(e) = crate::keys::KeyChord::parse(k)
        {
            warns.push(format!("workspace {label:?}: invalid key — {e}"));
        }
        if w.views.is_empty() {
            warns.push(format!("workspace {label:?}: no [[workspaces.views]]"));
        }
        for v in &w.views {
            if v.resource.trim().is_empty() {
                warns.push(format!("workspace {label:?}: a view is missing `resource`"));
            }
            if let Some(kind) = &v.view
                && !matches!(kind.as_str(), "xray" | "pulse")
            {
                warns.push(format!(
                    "workspace {label:?}: unknown view {kind:?} (expected xray/pulse) — ignored"
                ));
            }
        }
    }
    warns
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Guardrail {
    pub contexts: Vec<String>,
    pub namespaces: Vec<String>,
    pub resources: Vec<String>,
    pub actions: Vec<String>,
    pub deny: bool,
    pub confirmation: Option<String>,
    pub max_bulk: Option<usize>,
    pub reason: Option<String>,
}

pub const MAX_MOUSE_SCROLL_LINES: u16 = 100;

pub fn mouse_scroll_lines(value: Option<u16>, warnings: &mut Vec<String>) -> u16 {
    match value {
        None => 3,
        Some(0) => {
            warnings.push("mouse_scroll_lines: 0 is not allowed — using 1".into());
            1
        }
        Some(n) if n > MAX_MOUSE_SCROLL_LINES => {
            warnings.push(format!(
                "mouse_scroll_lines: {n} is above the maximum of {MAX_MOUSE_SCROLL_LINES} — using {MAX_MOUSE_SCROLL_LINES}"
            ));
            MAX_MOUSE_SCROLL_LINES
        }
        Some(n) => n,
    }
}

pub fn save_dir(value: Option<&str>) -> Result<PathBuf, String> {
    expand_save_dir(value, home_dir().as_deref())
}

fn expand_save_dir(value: Option<&str>, home: Option<&std::ffi::OsStr>) -> Result<PathBuf, String> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(std::env::temp_dir());
    };
    let rest = match value.strip_prefix('~') {
        Some("") => "",
        Some(rest) if rest.starts_with('/') || rest.starts_with('\\') => {
            rest.trim_start_matches(['/', '\\'])
        }
        _ => return Ok(PathBuf::from(value)),
    };
    let home = home
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("save_dir {value}: HOME is not set"))?;
    let mut path = PathBuf::from(home);
    if !rest.is_empty() {
        path.push(rest);
    }
    Ok(path)
}

pub fn guardrail_warnings(guardrails: &[Guardrail]) -> Vec<String> {
    let mut warns = Vec::new();
    for (i, g) in guardrails.iter().enumerate() {
        if let Some(c) = &g.confirmation
            && !matches!(
                c.as_str(),
                "confirm" | "type-resource-name" | "type-context-name"
            )
        {
            warns.push(format!(
                "guardrail #{}: unknown confirmation {c:?} (expected confirm/type-resource-name/type-context-name) — treated as confirm",
                i + 1
            ));
        }
    }
    warns
}

pub fn bookmark_warnings(bookmarks: &[Bookmark]) -> Vec<String> {
    let mut warns = Vec::new();
    for b in bookmarks {
        let label = if b.name.is_empty() {
            "<unnamed>"
        } else {
            &b.name
        };
        if b.name.trim().is_empty() {
            warns.push("bookmark: missing `name`".into());
        }
        if b.resource.trim().is_empty() {
            warns.push(format!("bookmark {label:?}: missing `resource`"));
        }
        if let Some(k) = &b.key
            && let Err(e) = crate::keys::KeyChord::parse(k)
        {
            warns.push(format!("bookmark {label:?}: invalid key — {e}"));
        }
        if let Some(v) = &b.view
            && !matches!(v.as_str(), "xray" | "pulse")
        {
            warns.push(format!(
                "bookmark {label:?}: unknown view {v:?} (expected xray/pulse) — ignored"
            ));
        }
    }
    warns
}

const PLUGIN_PLACEHOLDERS: &[&str] = &[
    "$NAMESPACE",
    "$NS",
    "$NAME",
    "$CONTEXT",
    "$CLUSTER",
    "$RESOURCE",
    "$GROUP",
    "$VERSION",
    "$KIND",
    "$FILTER",
    "$SKIN",
];

pub fn plugin_warnings(plugins: &[Plugin]) -> Vec<String> {
    let mut warns = Vec::new();
    for p in plugins {
        if !(p.key.is_empty() && p.palette.is_some())
            && let Err(e) = crate::keys::KeyChord::parse(&p.key)
        {
            warns.push(format!("plugin {:?}: invalid key — {e}", p.name));
        }
        if let Some(o) = &p.output
            && !matches!(o.as_str(), "terminal" | "popup" | "background" | "report")
        {
            warns.push(format!(
                "plugin {:?}: unknown output {o:?} (expected terminal/popup/background/report) — using terminal",
                p.name
            ));
        }
        if let Some(prompt) = &p.prompt
            && !matches!(prompt.as_str(), "missing" | "always")
        {
            warns.push(format!(
                "plugin {:?}: unknown prompt {prompt:?} (expected missing/always) — using missing",
                p.name
            ));
        }
        if let Some(t) = &p.timeout
            && let Err(e) = crate::providers::parse_lookback(t)
        {
            warns.push(format!("plugin {:?}: timeout: {e} — using 30s", p.name));
        }
        if p.shell
            && let Some(placeholder) = PLUGIN_PLACEHOLDERS
                .iter()
                .find(|placeholder| p.command.contains(**placeholder))
        {
            warns.push(format!(
                "plugin {:?}: shell command contains {placeholder}, which sofka does not expand there — pass it in args and use \"$1\"",
                p.name
            ));
        }
        if !p.shell
            && let Some(shell) = Path::new(&p.command).file_name().and_then(|s| s.to_str())
            && crate::k9s_import::SHELLS.contains(&shell)
            && let Some(placeholder) = p
                .args
                .windows(2)
                .filter(|pair| crate::k9s_import::shell_command_flag(shell, &pair[0]))
                .find_map(|pair| PLUGIN_PLACEHOLDERS.iter().find(|p| pair[1].contains(**p)))
        {
            let instruction = if shell == "fish" {
                "append it as its own argument immediately after the script and read it as \"$argv[1]\""
            } else {
                "append a name for $0 after the script, then append the value as its own argument and read it as \"$1\""
            };
            warns.push(format!(
                "plugin {:?}: {placeholder} is pasted into the script text given to {shell} -c, where an object name is parsed as shell syntax; {instruction}",
                p.name
            ));
        }
    }
    warns
}

pub struct Resolved {
    pub config: Config,
    pub skin_override: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Default)]
pub struct ConfigLoader {
    base: Option<toml::Value>,
    base_file: Option<PathBuf>,
    dir: Option<PathBuf>,
    xdg_config_dirs: Vec<PathBuf>,
    xdg_data_dirs: Vec<PathBuf>,
}

impl ConfigLoader {
    pub fn load() -> (Self, Vec<String>) {
        let dir = config_dir();
        let xdg_config_dirs = xdg_config_dirs();
        let xdg_data_dirs = xdg_data_dirs();
        let empty = Self {
            base: None,
            base_file: None,
            dir: dir.clone(),
            xdg_config_dirs: xdg_config_dirs.clone(),
            xdg_data_dirs: xdg_data_dirs.clone(),
        };
        match empty.reload() {
            Ok(loader) => (loader, Vec::new()),
            Err(e) => {
                eprintln!("warning: ignoring invalid {e}");
                (
                    Self {
                        base: None,
                        base_file: None,
                        dir,
                        xdg_config_dirs,
                        xdg_data_dirs,
                    },
                    vec![e],
                )
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn from_dir(dir: Option<PathBuf>) -> Self {
        Self::from_dirs(dir, Vec::new(), Vec::new())
    }

    #[cfg(test)]
    pub(crate) fn from_dirs(
        dir: Option<PathBuf>,
        xdg_config_dirs: Vec<PathBuf>,
        xdg_data_dirs: Vec<PathBuf>,
    ) -> Self {
        let base_file = dir.as_ref().and_then(|d| document::select(d).ok());
        let base = base_file
            .as_ref()
            .and_then(|path| read_value(path).ok().flatten());
        Self {
            base,
            base_file,
            dir,
            xdg_config_dirs,
            xdg_data_dirs,
        }
    }

    pub fn reload(&self) -> Result<Self, String> {
        let dir = self.dir.clone();
        let Some(directory) = &dir else {
            return Ok(Self {
                base: None,
                base_file: None,
                dir: None,
                xdg_config_dirs: self.xdg_config_dirs.clone(),
                xdg_data_dirs: self.xdg_data_dirs.clone(),
            });
        };
        let path = document::select(directory)?;
        let base = match std::fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", path.display())),
            Ok(text) => {
                Some(validate_file(&path, &text).map_err(|e| format!("{}: {e}", path.display()))?)
            }
        };
        Ok(Self {
            base,
            base_file: Some(path),
            dir,
            xdg_config_dirs: self.xdg_config_dirs.clone(),
            xdg_data_dirs: self.xdg_data_dirs.clone(),
        })
    }

    pub fn base_path(&self) -> Option<PathBuf> {
        self.base_file
            .clone()
            .or_else(|| self.base_paths().into_iter().next())
    }

    pub fn base_paths(&self) -> Vec<PathBuf> {
        self.dir
            .as_ref()
            .map(|d| document::paths(d))
            .unwrap_or_default()
    }

    pub fn has_base(&self) -> bool {
        self.base.is_some()
    }

    pub fn base_value(&self) -> Option<&toml::Value> {
        self.base.as_ref()
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn xdg_dropin_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for dir in self.xdg_data_dirs.iter().rev() {
            if self.dir.as_ref() == Some(dir) || self.xdg_config_dirs.contains(dir) {
                continue;
            }
            paths.extend(conf_d_files(dir));
        }
        for dir in self.xdg_config_dirs.iter().rev() {
            if self.dir.as_ref() == Some(dir) {
                continue;
            }
            paths.extend(conf_d_files(dir));
        }
        paths
    }

    pub fn dropin_paths(&self) -> Vec<PathBuf> {
        let Some(dir) = &self.dir else {
            return Vec::new();
        };
        conf_d_files(dir)
    }

    pub fn plugin_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(dir) = &self.dir {
            dirs.push(dir.join("plugins"));
        }
        for dir in &self.xdg_data_dirs {
            if self.dir.as_ref() == Some(dir) {
                continue;
            }
            dirs.push(dir.join("plugins"));
        }
        dirs
    }

    pub fn override_paths(&self, context: &str, cluster: &str) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Some(cluster_dir) = self.cluster_dir(cluster) {
            paths.extend(document::paths(&cluster_dir));
            if let Some(context_dir) = self.context_dir(context, cluster) {
                paths.extend(document::paths(&context_dir));
            }
        }
        paths
    }

    pub fn cluster_dir(&self, cluster: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        (!cluster.is_empty()).then(|| dir.join("clusters").join(sanitize(cluster)))
    }

    pub fn context_dir(&self, context: &str, cluster: &str) -> Option<PathBuf> {
        let cluster_dir = self.cluster_dir(cluster)?;
        (!context.is_empty()).then(|| cluster_dir.join(sanitize(context)))
    }

    pub fn resolve(&self, context: &str, cluster: &str) -> Resolved {
        self.resolve_inner(context, cluster, true)
    }

    pub fn resolve_read_only(&self, context: &str, cluster: &str) -> Resolved {
        self.resolve_inner(context, cluster, false)
    }

    pub fn context_badges(&self, contexts: &[(String, String)]) -> HashMap<String, ContextBadge> {
        contexts
            .iter()
            .filter_map(|(context, cluster)| {
                let (config, _) = self.layered(context, cluster, false, &mut Vec::new());
                let badge = config.context_badge.compile().0?;
                Some((context.clone(), badge))
            })
            .collect()
    }

    fn layered(
        &self,
        context: &str,
        cluster: &str,
        migrate: bool,
        warnings: &mut Vec<String>,
    ) -> (Config, toml::Value) {
        let mut overlay = toml::Value::Table(toml::map::Map::new());
        let mut migrations = Vec::new();
        let mut merged = toml::Value::Table(toml::Table::new());
        let mut config = Config::default();

        for path in self.xdg_dropin_paths() {
            apply_dropin(&path, &mut merged, &mut config, &mut migrations, warnings);
        }

        if let Some(mut raw_base) = self.base.clone() {
            let mut base_warnings = Vec::new();
            let base_migration = self
                .base_path()
                .and_then(|path| key_migration::prepare(&mut raw_base, &path, &mut base_warnings));
            let mut candidate = merged.clone();
            match merge_config(&mut candidate, raw_base)
                .and_then(|()| candidate.clone().try_into::<Config>())
            {
                Ok(cfg) => {
                    merged = candidate;
                    config = cfg;
                    warnings.extend(base_warnings);
                    if let Some(migration) = base_migration {
                        migrations.push(migration);
                    }
                }
                Err(e) => {
                    warnings.push(format!("ignoring invalid base config: {e}"));
                }
            }
        }

        for path in self.dropin_paths() {
            apply_dropin(&path, &mut merged, &mut config, &mut migrations, warnings);
        }

        for path in self.override_paths(context, cluster) {
            match read_value(&path) {
                Ok(Some(mut v)) => {
                    let mut layer_warnings = Vec::new();
                    let migration = key_migration::prepare(&mut v, &path, &mut layer_warnings);
                    let mut candidate = merged.clone();
                    match merge_config(&mut candidate, v.clone())
                        .and_then(|()| candidate.clone().try_into::<Config>())
                    {
                        Ok(next_config) => {
                            merged = candidate;
                            config = next_config;
                            merge(&mut overlay, v);
                            warnings.extend(layer_warnings);
                            if let Some(migration) = migration {
                                migrations.push(migration);
                            }
                        }
                        Err(e) => {
                            warnings.push(format!("ignoring invalid {}: {e}", path.display()));
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => warnings.push(format!("ignoring invalid {}: {e}", path.display())),
            }
        }

        if migrate && !migrations.is_empty() {
            key_migration::finish(
                migrations,
                crate::keymap::Keymap::compile(&config.keys).is_ok(),
                warnings,
            );
        }
        (config, overlay)
    }

    fn resolve_inner(&self, context: &str, cluster: &str, migrate: bool) -> Resolved {
        let mut warnings = Vec::new();
        let (mut config, overlay) = self.layered(context, cluster, migrate, &mut warnings);
        for dir in self.plugin_dirs() {
            crate::plugins::load_packages(&dir, &mut config.plugins, &mut warnings);
        }
        for bundled in crate::plugins::bundled() {
            match bundled {
                Ok(p) => {
                    if !config.plugins.iter().any(|old| {
                        old.name == p.name || (p.palette.is_some() && old.palette == p.palette)
                    }) {
                        config.plugins.push(p);
                    }
                }
                Err(e) => warnings.push(e),
            }
        }
        let skin_override = overlay
            .get("skin")
            .and_then(|s| s.get("name"))
            .and_then(|n| n.as_str())
            .map(String::from);
        Resolved {
            config,
            skin_override,
            warnings,
        }
    }
}

fn merge_config(base: &mut toml::Value, mut overlay: toml::Value) -> Result<(), toml::de::Error> {
    let controls: PluginMergeControls = overlay.clone().try_into()?;
    let Some(table) = overlay.as_table_mut() else {
        return Ok(());
    };
    table.remove("plugins_merge");
    table.remove("plugins_remove");
    if let Some(entries) = base.get_mut("plugins").and_then(toml::Value::as_array_mut) {
        entries.retain(|entry| {
            !entry
                .get("name")
                .and_then(toml::Value::as_str)
                .is_some_and(|name| {
                    controls
                        .plugins_remove
                        .iter()
                        .any(|removed| removed == name)
                })
        });
    }
    if controls.plugins_merge == PluginMergeMode::Name
        && let Some(toml::Value::Array(entries)) = table.get("plugins")
    {
        let mut combined = base
            .get("plugins")
            .and_then(toml::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let incoming = combined
            .drain(..)
            .chain(entries.iter().cloned())
            .collect::<Vec<_>>();
        for entry in incoming {
            let name = entry.get("name").and_then(toml::Value::as_str);
            if let Some(index) = combined.iter().position(|old| {
                name.is_some() && old.get("name").and_then(toml::Value::as_str) == name
            }) {
                combined[index] = entry;
            } else {
                combined.push(entry);
            }
        }
        table.insert("plugins".into(), toml::Value::Array(combined));
    }
    merge(base, overlay);
    Ok(())
}

fn merge(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(b), toml::Value::Table(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(slot) if slot.is_table() && v.is_table() => merge(slot, v),
                    _ => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (slot, v) => *slot = v,
    }
}

fn validate(text: &str) -> Result<toml::Value, toml::de::Error> {
    toml::from_str::<Config>(text)?;
    parse_doc(text)
}

pub fn file_state(path: &Path) -> &'static str {
    state_of(read_value(path))
}

pub fn dropin_state(path: &Path) -> &'static str {
    state_of(read_dropin(path))
}

fn state_of(result: Result<Option<toml::Value>, String>) -> &'static str {
    match result {
        Ok(Some(_)) => "loaded",
        Ok(None) => "absent",
        Err(_) => "invalid - skipped",
    }
}

pub fn level_file(dir: &Path) -> Result<PathBuf, String> {
    document::select(dir)
}

fn read_value(path: &Path) -> Result<Option<toml::Value>, String> {
    if let Some(dir) = path.parent() {
        document::select(dir)?;
    }
    read_file(path)
}

fn read_dropin(path: &Path) -> Result<Option<toml::Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => validate_file(path, &text).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn read_file(path: &Path) -> Result<Option<toml::Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let value = document::parse(path, &text)?;
            let _: PluginMergeControls = value
                .clone()
                .try_into()
                .map_err(|e: toml::de::Error| e.to_string())?;
            Ok(Some(value))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn validate_file(path: &Path, text: &str) -> Result<toml::Value, String> {
    if !document::is_yaml(path) {
        return validate(text).map_err(|e| e.to_string());
    }
    let value = document::parse(path, text)?;
    let _: Config = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| e.to_string())?;
    Ok(value)
}

pub fn read_layer(path: &Path) -> Result<Option<toml::Value>, String> {
    read_dropin(path)
}

pub fn merge_layers(layers: impl IntoIterator<Item = toml::Value>) -> toml::Value {
    let mut merged = toml::Value::Table(toml::Table::new());
    for layer in layers {
        let mut next = merged.clone();
        if merge_config(&mut next, layer).is_ok() && next.clone().try_into::<Config>().is_ok() {
            merged = next;
        }
    }
    merged
}

pub fn parse_yaml(text: &str) -> Result<Config, String> {
    let value = document::parse(Path::new("config.yaml"), text)?;
    value.try_into().map_err(|e: toml::de::Error| e.to_string())
}

// Parse a TOML *document* into a `Value::Table` (a bare `Value` parse would
// expect a single TOML value, not a document).
fn parse_doc(text: &str) -> Result<toml::Value, toml::de::Error> {
    text.parse::<toml::Table>().map(toml::Value::Table)
}

pub(crate) fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if s.chars().all(|c| c == '.') {
        "-".repeat(s.len().max(1))
    } else {
        s
    }
}

fn conf_d_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir.join("conf.d")) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("toml" | "yaml" | "yml")
            ) && path.is_file()
        })
        .collect();
    paths.sort();
    paths
}

fn apply_dropin(
    path: &Path,
    merged: &mut toml::Value,
    config: &mut Config,
    migrations: &mut Vec<key_migration::Migration>,
    warnings: &mut Vec<String>,
) {
    match read_dropin(path) {
        Ok(Some(mut v)) => {
            let mut layer_warnings = Vec::new();
            let migration = key_migration::prepare(&mut v, path, &mut layer_warnings);
            let mut candidate = merged.clone();
            match merge_config(&mut candidate, v)
                .and_then(|()| candidate.clone().try_into::<Config>())
            {
                Ok(next_config) => {
                    *merged = candidate;
                    *config = next_config;
                    warnings.extend(layer_warnings);
                    if let Some(migration) = migration {
                        migrations.push(migration);
                    }
                }
                Err(e) => {
                    warnings.push(format!("ignoring invalid {}: {e}", path.display()));
                }
            }
        }
        Ok(None) => {}
        Err(e) => warnings.push(format!("ignoring invalid {}: {e}", path.display())),
    }
}

pub(crate) fn config_dir() -> Option<PathBuf> {
    config_dir_from(
        std::env::var_os("SOFKA_CONFIG_DIR"),
        std::env::var_os("XDG_CONFIG_HOME"),
        home_dir(),
    )
}

pub(crate) fn home_dir() -> Option<std::ffi::OsString> {
    home_dir_from(
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
        cfg!(windows),
    )
}

fn home_dir_from(
    home: Option<std::ffi::OsString>,
    userprofile: Option<std::ffi::OsString>,
    windows: bool,
) -> Option<std::ffi::OsString> {
    home.filter(|path| !path.is_empty()).or_else(|| {
        windows
            .then_some(userprofile)
            .flatten()
            .filter(|path| !path.is_empty())
    })
}

fn config_dir_from(
    sofka_config_dir: Option<std::ffi::OsString>,
    xdg: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(dir) = sofka_config_dir.filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let base = xdg
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|path| !path.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("sofka"))
}

fn xdg_config_dirs() -> Vec<PathBuf> {
    xdg_dirs_from(
        std::env::var_os("XDG_CONFIG_DIRS"),
        if cfg!(unix) { &["/etc/xdg"] } else { &[] },
    )
}

fn xdg_data_dirs() -> Vec<PathBuf> {
    xdg_dirs_from(
        std::env::var_os("XDG_DATA_DIRS"),
        if cfg!(unix) {
            &["/usr/local/share", "/usr/share"]
        } else {
            &[]
        },
    )
}

// Parse an XDG search path (`XDG_CONFIG_DIRS` or `XDG_DATA_DIRS`) into
// `<entry>/sofka` directories in preference order (highest precedence first).
//
// Per the XDG Base Directory Specification:
// - Unset or empty falls back to `defaults`.
// - Empty entries and relative paths are ignored.
// - Duplicates are removed, keeping the first (highest-precedence) entry.
fn xdg_dirs_from(raw: Option<std::ffi::OsString>, defaults: &[&str]) -> Vec<PathBuf> {
    let raw = raw.filter(|v| !v.is_empty());
    let entries: Vec<PathBuf> = match raw {
        Some(ref val) => std::env::split_paths(val)
            .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
            .collect(),
        None => defaults.iter().map(PathBuf::from).collect(),
    };
    let mut out = Vec::new();
    for base in entries {
        let dir = base.join("sofka");
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_dir_defaults_to_temp_and_expands_home() {
        let home = Some(std::ffi::OsStr::new("/home/me"));
        assert_eq!(expand_save_dir(None, home), Ok(std::env::temp_dir()));
        assert_eq!(expand_save_dir(Some("  "), home), Ok(std::env::temp_dir()));
        assert_eq!(
            expand_save_dir(Some("~"), home),
            Ok(PathBuf::from("/home/me"))
        );
        assert_eq!(
            expand_save_dir(Some("~/"), home),
            Ok(PathBuf::from("/home/me"))
        );
        assert_eq!(
            expand_save_dir(Some(r"~\"), home),
            Ok(PathBuf::from("/home/me"))
        );
        assert_eq!(
            expand_save_dir(Some("~/k8s/dumps"), home),
            Ok(PathBuf::from("/home/me/k8s/dumps"))
        );
        assert_eq!(
            expand_save_dir(
                Some(r"~\k8s\dumps"),
                Some(std::ffi::OsStr::new(r"C:\Users\me"))
            ),
            Ok(PathBuf::from(r"C:\Users\me").join(r"k8s\dumps"))
        );
        assert_eq!(
            expand_save_dir(
                Some("~/k8s/dumps"),
                Some(std::ffi::OsStr::new(r"C:\Users\me"))
            ),
            Ok(PathBuf::from(r"C:\Users\me").join("k8s/dumps"))
        );
        assert_eq!(
            expand_save_dir(Some("/srv/dumps"), home),
            Ok(PathBuf::from("/srv/dumps"))
        );
        assert_eq!(
            expand_save_dir(Some("~other/dumps"), home),
            Ok(PathBuf::from("~other/dumps"))
        );
        assert_eq!(
            expand_save_dir(Some(r"~other\dumps"), home),
            Ok(PathBuf::from(r"~other\dumps"))
        );
        assert!(
            expand_save_dir(Some("~/dumps"), None)
                .unwrap_err()
                .contains("HOME is not set")
        );
        assert_eq!(
            home_dir_from(None, Some(std::ffi::OsString::from(r"C:\Users\me")), true),
            Some(std::ffi::OsString::from(r"C:\Users\me"))
        );
        assert_eq!(
            home_dir_from(None, Some(std::ffi::OsString::from(r"C:\Users\me")), false),
            None
        );
        let toml: Config = toml::from_str("save_dir = \"~/dumps\"").unwrap();
        let yaml: Config = serde_yaml::from_str("save_dir: ~/dumps\n").unwrap();
        assert_eq!(toml.save_dir.as_deref(), Some("~/dumps"));
        assert_eq!(yaml.save_dir.as_deref(), Some("~/dumps"));
    }

    #[test]
    fn forward_warnings_validates_port_bounds() {
        let mk = |name: &str, ports: &str| Forward {
            name: name.into(),
            target: "svc/api".into(),
            namespace: "default".into(),
            ports: ports.into(),
            autostart: false,
            contexts: Vec::new(),
        };
        for valid in ["80", "8080:80", "1:65535"] {
            assert!(
                forward_warnings(&[mk("ok", valid)]).is_empty(),
                "expected valid ports: {valid:?}"
            );
        }
        for invalid in [
            "",
            "   ",
            " 8080:443 ",
            " 8080 : 80 ",
            "0",
            "0:80",
            "80:0",
            "65536:80",
            "80:65536",
            "999999999:0",
            "+80:80",
            "abc:80",
            "80:abc",
            ":80",
            "80:",
            "80:80:80",
        ] {
            let warns = forward_warnings(&[mk("bad", invalid)]);
            assert_eq!(
                warns.len(),
                1,
                "expected warning for {invalid:?}: {warns:?}"
            );
            assert!(warns[0].contains("not LOCAL:REMOTE"), "{warns:?}");
        }
    }

    #[test]
    fn detail_wrap_defaults_and_formats() {
        assert!(!Config::default().detail_wrap);
        assert!(!toml::from_str::<Config>("").unwrap().detail_wrap);
        for enabled in [false, true] {
            let toml: Config = toml::from_str(&format!("detail_wrap = {enabled}")).unwrap();
            let yaml: Config = serde_yaml::from_str(&format!("detail_wrap: {enabled}\n")).unwrap();
            assert_eq!(toml.detail_wrap, enabled);
            assert_eq!(yaml.detail_wrap, enabled);
        }
    }

    #[test]
    fn rbac_rule_list_defaults_and_formats() {
        assert!(!Config::default().rbac_rule_list);
        for enabled in [false, true] {
            let toml: Config = toml::from_str(&format!("rbac_rule_list = {enabled}")).unwrap();
            let yaml: Config =
                serde_yaml::from_str(&format!("rbac_rule_list: {enabled}\n")).unwrap();
            assert_eq!(toml.rbac_rule_list, enabled);
            assert_eq!(yaml.rbac_rule_list, enabled);
        }
    }

    #[test]
    fn every_config_format_combination_uses_the_same_merge_rules() {
        let dir = std::env::temp_dir().join(format!("sofka-format-matrix-{}", std::process::id()));
        for base in ["toml", "yaml", "yml"] {
            for cluster in ["toml", "yaml", "yml"] {
                for context in ["toml", "yaml", "yml"] {
                    let cluster_dir = dir.join("clusters/prod");
                    let context_dir = cluster_dir.join("admin");
                    std::fs::create_dir_all(&context_dir).unwrap();
                    for (directory, extension, text) in [
                        (
                            &dir,
                            base,
                            "readonly = true\nfavorite_namespaces = ['base']\n[aliases]\npo = 'pods'\n[skin]\nname = 'nord'\n[keys.command]\ndown = ['f7', 'f8']\n",
                        ),
                        (
                            &cluster_dir,
                            cluster,
                            "favorite_namespaces = ['cluster']\n[aliases]\ndep = 'deployments'\n[skin]\nbackground = true\n",
                        ),
                        (
                            &context_dir,
                            context,
                            "readonly = false\nfavorite_namespaces = []\n[keys.command]\ndown = ['f9']\n",
                        ),
                    ] {
                        let text = if extension == "toml" {
                            text.into()
                        } else {
                            serde_yaml::to_string(&parse_doc(text).unwrap()).unwrap()
                        };
                        std::fs::write(directory.join(format!("config.{extension}")), text)
                            .unwrap();
                    }
                    let loader = ConfigLoader {
                        dir: Some(dir.clone()),
                        ..Default::default()
                    }
                    .reload()
                    .unwrap();
                    let resolved = loader.resolve("admin", "prod");
                    assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);
                    assert!(!resolved.config.readonly);
                    assert!(resolved.config.favorite_namespaces.is_empty());
                    assert_eq!(resolved.config.aliases.len(), 2);
                    assert_eq!(resolved.config.skin.name.as_deref(), Some("nord"));
                    assert!(resolved.config.skin.background);
                    assert_eq!(
                        resolved.config.keys.0["command"]["down"]
                            .as_array()
                            .unwrap(),
                        &[toml::Value::String("f9".into())]
                    );
                    assert_eq!(loader.base_path(), Some(dir.join(format!("config.{base}"))));
                    std::fs::remove_dir_all(&dir).unwrap();
                }
            }
        }
    }

    #[test]
    fn yaml_conflicts_and_invalid_overrides_report_the_source() {
        let dir = std::env::temp_dir().join(format!("sofka-yaml-invalid-{}", std::process::id()));
        let cluster_dir = dir.join("clusters/prod");
        std::fs::create_dir_all(&cluster_dir).unwrap();
        std::fs::write(dir.join("config.yaml"), "readonly: true\n").unwrap();
        let loader = ConfigLoader {
            dir: Some(dir.clone()),
            ..Default::default()
        }
        .reload()
        .unwrap();
        for text in ["readonly: [", "readonly: 'yes'"] {
            std::fs::write(cluster_dir.join("config.yml"), text).unwrap();
            let resolved = loader.resolve("admin", "prod");
            assert!(resolved.config.readonly);
            assert!(!resolved.warnings.is_empty());
        }
        std::fs::write(dir.join("config.yml"), "readonly: false\n").unwrap();
        let error = loader.reload().err().unwrap();
        assert!(error.contains("conflicting config files"));
        assert!(error.contains("config.yaml") && error.contains("config.yml"));
        assert!(loader.resolve("", "").config.readonly);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn journal_config_defaults_and_overrides() {
        let cfg = Config::default();
        assert!(!cfg.journal.enabled);
        assert_eq!(
            cfg.journal.path(),
            crate::diagnostics::state_dir().join("journal.jsonl")
        );
        assert_eq!(cfg.journal.max_bytes(), 8 * 1024 * 1024);
        let cfg: Config =
            toml::from_str("[journal]\nenabled = true\nfile = 'actions.jsonl'\nmax_size_mb = 0")
                .unwrap();
        assert!(cfg.journal.enabled);
        assert_eq!(cfg.journal.path(), PathBuf::from("actions.jsonl"));
        assert_eq!(cfg.journal.max_bytes(), 64 * 1024);
    }

    #[test]
    fn native_describe_is_experimental_and_opt_in_in_both_formats() {
        assert!(!Config::default().experimental.native_describe);
        let toml: Config = toml::from_str("[experimental]\nnative_describe = true").unwrap();
        let yaml: Config =
            serde_yaml::from_str("experimental:\n  native_describe: true\n").unwrap();
        assert!(toml.experimental.native_describe);
        assert!(yaml.experimental.native_describe);
        assert!(toml::from_str::<Config>("[experimental]\nnative_describe = 'yes'").is_err());
    }

    #[test]
    fn compact_mode_defaults_false_and_accepts_booleans() {
        assert!(!Config::default().compact_mode);
        for (text, expected) in [
            ("", false),
            ("compact_mode = false", false),
            ("compact_mode = true", true),
        ] {
            let cfg: Config = toml::from_str(text).unwrap();
            assert_eq!(cfg.compact_mode, expected);
        }
        assert!(toml::from_str::<Config>("compact_mode = 'true'").is_err());
    }

    #[test]
    fn parses_full_config() {
        let toml = r#"
            default_namespace = "kube-system"
            default_resource  = "deployments"

            [aliases]
            dep = "deployments"

            [[plugins]]
            key = "g"
            name = "argocd-sync"
            command = "argocd"
            args = ["app", "sync", "$NAME"]
            scopes = ["deployments"]
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.default_namespace.as_deref(), Some("kube-system"));
        assert_eq!(
            cfg.aliases.get("dep").map(String::as_str),
            Some("deployments")
        );
        assert_eq!(cfg.plugins.len(), 1);
        let p = &cfg.plugins[0];
        assert_eq!(p.key, "g");
        assert_eq!(p.args, vec!["app", "sync", "$NAME"]);
        assert_eq!(p.scopes, vec!["deployments"]);
    }

    #[test]
    fn parses_rich_plugin_fields() {
        let toml = r#"
            [[plugins]]
            key = "shift-y"
            name = "yaml"
            command = "kubectl"
            args = ["get", "$RESOURCE", "$NAME"]
            mutating = false
            dangerous = true
            shell = true
            output = "popup"
            timeout = "45s"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let p = &cfg.plugins[0];
        assert_eq!(p.mutating, Some(false));
        assert!(p.dangerous && p.shell);
        assert_eq!(p.output.as_deref(), Some("popup"));
        assert_eq!(p.timeout.as_deref(), Some("45s"));
        assert!(plugin_warnings(&cfg.plugins).is_empty());

        let cfg: Config =
            toml::from_str("[[plugins]]\nkey = \"g\"\nname = \"x\"\ncommand = \"true\"").unwrap();
        let p = &cfg.plugins[0];
        assert_eq!(p.mutating, None);
        assert!(!p.confirm && !p.dangerous && !p.shell);
        assert!(p.output.is_none());
    }

    #[test]
    fn parses_bookmarks_and_flags_problems() {
        let cfg: Config = toml::from_str(
            r#"
            [[bookmarks]]
            key = "!"
            name = "Prod API failures"
            resource = "pods"
            context = "prod-eu"
            namespace = "checkout"
            filter = "status!=Running -l app=api"
            sort = "RESTARTS:desc"
            view = "xray"
        "#,
        )
        .unwrap();
        let b = &cfg.bookmarks[0];
        assert_eq!(b.name, "Prod API failures");
        assert_eq!(b.resource, "pods");
        assert_eq!(b.context.as_deref(), Some("prod-eu"));
        assert_eq!(b.namespace.as_deref(), Some("checkout"));
        assert_eq!(b.sort.as_deref(), Some("RESTARTS:desc"));
        assert_eq!(b.view.as_deref(), Some("xray"));
        assert!(bookmark_warnings(&cfg.bookmarks).is_empty());

        let bad: Config = toml::from_str(
            r#"
            [[bookmarks]]
            name = ""
            resource = ""
            key = "hyper-x"
            view = "sidebar"
        "#,
        )
        .unwrap();
        let w = bookmark_warnings(&bad.bookmarks);
        assert!(w.iter().any(|s| s.contains("missing `name`")), "{w:?}");
        assert!(w.iter().any(|s| s.contains("missing `resource`")), "{w:?}");
        assert!(w.iter().any(|s| s.contains("invalid key")), "{w:?}");
        assert!(w.iter().any(|s| s.contains("unknown view")), "{w:?}");
    }

    #[test]
    fn parses_workspaces_and_flags_problems() {
        let cfg: Config = toml::from_str(
            r#"
            [[workspaces]]
            key = "ctrl-w"
            name = "Checkout ops"
            context = "prod-eu"

            [[workspaces.views]]
            name = "API pods"
            resource = "pods"
            namespace = "checkout"
            filter = "-l app=api"
            sort = "RESTARTS:desc"

            [[workspaces.views]]
            name = "Ingress"
            resource = "ingresses"
        "#,
        )
        .unwrap();
        let w = &cfg.workspaces[0];
        assert_eq!(w.name, "Checkout ops");
        assert_eq!(w.context.as_deref(), Some("prod-eu"));
        assert_eq!(w.views.len(), 2);
        assert_eq!(w.views[0].resource, "pods");
        assert!(workspace_warnings(&cfg.workspaces).is_empty());

        let bad: Config = toml::from_str(
            r#"
            [[workspaces]]
            name = ""
            key = "hyper-x"
        "#,
        )
        .unwrap();
        let warns = workspace_warnings(&bad.workspaces);
        assert!(
            warns.iter().any(|s| s.contains("missing `name`")),
            "{warns:?}"
        );
        assert!(warns.iter().any(|s| s.contains("invalid key")), "{warns:?}");
        assert!(
            warns.iter().any(|s| s.contains("no [[workspaces.views]]")),
            "{warns:?}"
        );
    }

    #[test]
    fn plugin_warnings_flag_bad_output_and_timeout() {
        let cfg: Config = toml::from_str(
            r#"
            [[plugins]]
            key = "ctrl-x"
            name = "bad"
            command = "true"
            output = "sidebar"
            timeout = "soon"
        "#,
        )
        .unwrap();
        let w = plugin_warnings(&cfg.plugins);
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w.iter().any(|s| s.contains("unknown output")));
        assert!(w.iter().any(|s| s.contains("timeout")));
    }

    #[test]
    fn plugin_warnings_flag_shell_script_placeholders() {
        let cfg: Config = toml::from_str(
            r#"
            [[plugins]]
            key = "ctrl-x"
            name = "script"
            command = 'kubectl logs -n $NAMESPACE "$1"'
            args = ["$NAME"]
            shell = true

            [[plugins]]
            key = "ctrl-y"
            name = "positional"
            command = 'kubectl logs -n "$1" "$2"'
            args = ["$NAMESPACE", "$NAME"]
            shell = true

            [[plugins]]
            key = "ctrl-z"
            name = "direct"
            command = "$NAME"
        "#,
        )
        .unwrap();
        let w = plugin_warnings(&cfg.plugins);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].contains("\"script\"") && w[0].contains("$NAMESPACE"),
            "{w:?}"
        );
    }

    #[test]
    fn plugin_script_placeholder_warns() {
        let mut cfg: Config = toml::from_str(
            r#"
            [[plugins]]
            key = "ctrl-x"
            name = "script"
            command = "bash"
            args = ["-l", "-c", "echo $NAME $NAMESPACE"]
        "#,
        )
        .unwrap();
        for shell in crate::k9s_import::SHELLS {
            cfg.plugins[0].command = format!("/bin/{shell}");
            for flag in ["-c", "-lc", "-ec"] {
                cfg.plugins[0].args[1] = flag.into();
                let w = plugin_warnings(&cfg.plugins);
                assert_eq!(w.len(), 1, "{w:?}");
                assert!(w[0].contains("plugin \"script\":"), "{w:?}");
                assert!(
                    w[0].contains("$NAMESPACE is pasted into the script text"),
                    "{w:?}"
                );
                assert!(w[0].contains(&format!("{shell} -c")), "{w:?}");
                if *shell == "fish" {
                    assert!(w[0].contains("read it as \"$argv[1]\""), "{w:?}");
                    assert!(w[0].contains("immediately after the script"), "{w:?}");
                    assert!(!w[0].contains("$0") && !w[0].contains("$1"), "{w:?}");
                } else {
                    assert!(w[0].contains("read it as \"$1\""), "{w:?}");
                    assert!(w[0].contains("a name for $0 after the script"), "{w:?}");
                }
            }
        }
    }

    #[test]
    fn plugin_positional_script_does_not_warn() {
        let cfg: Config = toml::from_str(
            r#"
            [[plugins]]
            key = "ctrl-x"
            name = "positional"
            command = "bash"
            args = ["-c", 'echo "$1"', "sofka", "$NAME"]

            [[plugins]]
            key = "ctrl-y"
            name = "direct"
            command = "echo"
            args = ["-c", "echo $NAME"]

            [[plugins]]
            key = "ctrl-z"
            name = "no-script"
            command = "bash"
            args = ["$NAME"]
        "#,
        )
        .unwrap();
        assert!(plugin_warnings(&cfg.plugins).is_empty());
    }

    #[test]
    fn parses_favorite_namespaces() {
        let cfg: Config =
            toml::from_str("favorite_namespaces = [\"kube-system\", \"monitoring\"]").unwrap();
        assert_eq!(cfg.favorite_namespaces, vec!["kube-system", "monitoring"]);
        let empty: Config = toml::from_str("").unwrap();
        assert!(empty.favorite_namespaces.is_empty());
    }

    #[test]
    fn empty_config_is_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.aliases.is_empty());
        assert!(cfg.plugins.is_empty());
        assert!(cfg.default_resource.is_none());
        assert!(cfg.providers.logs.is_none());
    }

    #[test]
    fn logging_defaults_to_off_under_the_state_dir() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.logging.level, "off");
        assert!(logging_warnings(&cfg.logging).is_empty());
        assert_eq!(cfg.logging.path(), crate::diagnostics::default_log_path());
        assert_eq!(cfg.logging.max_bytes(), 8 * 1024 * 1024);
    }

    #[test]
    fn parses_logging_section() {
        let toml = r#"
            [logging]
            level = "debug"
            file = "/tmp/sofka-test.log"
            max_size_mb = 2
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.logging.level, "debug");
        assert_eq!(cfg.logging.path(), PathBuf::from("/tmp/sofka-test.log"));
        assert_eq!(cfg.logging.max_bytes(), 2 * 1024 * 1024);
        assert!(logging_warnings(&cfg.logging).is_empty());
    }

    #[test]
    fn logging_bad_level_warns_and_empty_file_falls_back() {
        let cfg: Config = toml::from_str("[logging]\nlevel = \"chatty\"\nfile = \"\"\n").unwrap();
        let warnings = logging_warnings(&cfg.logging);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("chatty"), "{warnings:?}");
        assert!(warnings[1].contains("file is empty"), "{warnings:?}");
        assert_eq!(cfg.logging.path(), crate::diagnostics::default_log_path());
    }

    #[test]
    fn logging_rotation_floor_survives_a_zero() {
        let cfg: Config = toml::from_str("[logging]\nmax_size_mb = 0\n").unwrap();
        assert_eq!(cfg.logging.max_bytes(), 64 * 1024);
    }

    #[test]
    fn parses_providers_section() {
        let toml = r#"
            [providers.logs]
            type = "victorialogs"
            url = "https://vlogs.example.com"
            lookback = "2h"
            limit = 500

            [providers.logs.headers]
            Authorization = "Bearer token"

            [providers.logs.fields]
            pod = "pod_name"
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let logs = cfg.providers.logs.unwrap();
        assert_eq!(logs.kind, "victorialogs");
        assert_eq!(logs.url, "https://vlogs.example.com");
        assert_eq!(logs.lookback.as_deref(), Some("2h"));
        assert_eq!(logs.limit, Some(500));
        assert_eq!(
            logs.headers.get("Authorization").map(String::as_str),
            Some("Bearer token")
        );
        assert_eq!(logs.fields.pod.as_deref(), Some("pod_name"));
        assert!(logs.fields.namespace.is_none());
    }

    #[test]
    fn parses_thresholds_section() {
        let toml = r#"
            [thresholds]
            restarts = { warn = 3, critical = 10 }
            cpu = { warn = "200m", critical = "1" }
            memory = { warn = "256Mi", critical = "1Gi" }
            utilization = { critical = 95 }

            [thresholds.resources.pods]
            restarts = { warn = 5, critical = 20 }
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let t = &cfg.thresholds;
        let d = &t.defaults;
        assert_eq!(d.restarts.unwrap().warn, Some(3));
        assert_eq!(d.restarts.unwrap().critical, Some(10));
        assert_eq!(d.cpu.as_ref().unwrap().warn.as_deref(), Some("200m"));
        assert_eq!(d.memory.as_ref().unwrap().critical.as_deref(), Some("1Gi"));
        assert_eq!(d.utilization.unwrap().warn, None);
        assert_eq!(d.utilization.unwrap().critical, Some(95));
        let pods = t.resources.get("pods").unwrap();
        assert_eq!(pods.restarts.unwrap().warn, Some(5));
        assert_eq!(pods.restarts.unwrap().critical, Some(20));
    }

    #[test]
    fn empty_config_has_default_thresholds() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.thresholds.defaults.restarts.is_none());
        assert!(cfg.thresholds.resources.is_empty());
    }

    fn val(s: &str) -> toml::Value {
        parse_doc(s).unwrap()
    }

    #[test]
    fn plugin_name_merge_replaces_whole_entries_and_preserves_order() {
        let mut base = val(r#"
plugins = [
    { name = "a", command = "old", args = ["old"], mutating = false },
    { name = "b", command = "keep" },
    { name = "a", command = "duplicate" },
]
bookmarks = [{ name = "old", resource = "pods" }]
"#);
        merge_config(
            &mut base,
            val(r#"
plugins_merge = "name"
plugins = [
    { name = "a", command = "first" },
    { name = "c", command = "new" },
    { name = "a", command = "last" },
    { name = "A", command = "case-sensitive" },
]
bookmarks = []
"#),
        )
        .unwrap();
        let config: Config = base.clone().try_into().unwrap();
        assert_eq!(
            config
                .plugins
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c", "A"]
        );
        assert_eq!(config.plugins[0].command, "last");
        assert!(config.plugins[0].args.is_empty());
        assert_eq!(config.plugins[0].mutating, None);
        assert!(config.bookmarks.is_empty());
        assert!(base.get("plugins_merge").is_none());

        merge_config(&mut base, val("plugins_merge = 'name'\nplugins = []")).unwrap();
        assert_eq!(base["plugins"].as_array().unwrap().len(), 4);
        merge_config(&mut base, val("plugins = []")).unwrap();
        assert!(base["plugins"].as_array().unwrap().is_empty());
    }

    #[test]
    fn plugin_removal_runs_before_addition_and_does_not_carry_forward() {
        let mut base =
            val("plugins = [{ name = 'a', command = 'old' }, { name = 'b', command = 'keep' }]");
        merge_config(&mut base, val("plugins_remove = ['a', 'absent']")).unwrap();
        assert_eq!(base["plugins"].as_array().unwrap().len(), 1);
        merge_config(
            &mut base,
            val("plugins_merge = 'name'\nplugins = [{ name = 'a', command = 'new' }]"),
        )
        .unwrap();
        merge_config(&mut base, val("plugins_remove = ['b']\nplugins_merge = 'name'\nplugins = [{ name = 'b', command = 'redefined' }]")).unwrap();
        let config: Config = base.try_into().unwrap();
        assert_eq!(
            config
                .plugins
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(config.plugins[1].command, "redefined");
    }

    #[test]
    fn invalid_plugin_controls_do_not_change_the_base() {
        for text in [
            "plugins_merge = 'invalid'",
            "plugins_merge = true",
            "plugins_remove = 'a'",
            "plugins_remove = [1]",
        ] {
            assert!(validate(text).is_err(), "{text}");
            let mut base = val("plugins = [{ name = 'a', command = 'keep' }]");
            let before = base.clone();
            assert!(merge_config(&mut base, val(text)).is_err());
            assert_eq!(base, before);
        }
    }

    #[test]
    fn plugin_controls_follow_file_order_in_toml_and_yaml() {
        let dir = std::env::temp_dir().join(format!("sofka-plugin-merge-{}", std::process::id()));
        let context = dir.join("clusters/c1/ctx");
        std::fs::create_dir_all(&context).unwrap();
        std::fs::create_dir_all(dir.join("conf.d")).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "plugins_merge = 'name'\nplugins = [{ name = 'personal', command = 'base' }]",
        )
        .unwrap();
        std::fs::write(
            dir.join("conf.d/10-team.yaml"),
            "plugins_merge: name\nplugins:\n  - name: team\n    command: team\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("conf.d/20-personal.toml"),
            "plugins_merge = 'name'\nplugins = [{ name = 'personal', command = 'dropin' }]",
        )
        .unwrap();
        std::fs::write(dir.join("clusters/c1/config.yaml"), "plugins_merge: name\nplugins_remove: [team]\nplugins:\n  - name: personal\n    command: cluster\n").unwrap();
        std::fs::write(
            context.join("config.toml"),
            "plugins_merge = 'name'\nplugins = [{ name = 'personal', command = 'context' }]",
        )
        .unwrap();
        let loader = ConfigLoader::from_dir(Some(dir.clone()));
        for (ctx, cluster, command, team) in [
            ("", "", "dropin", true),
            ("", "c1", "cluster", false),
            ("ctx", "c1", "context", false),
        ] {
            let resolved = loader.resolve(ctx, cluster);
            assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);
            assert_eq!(
                resolved
                    .config
                    .plugins
                    .iter()
                    .find(|p| p.name == "personal")
                    .unwrap()
                    .command,
                command
            );
            assert_eq!(
                resolved.config.plugins.iter().any(|p| p.name == "team"),
                team
            );
        }
        std::fs::write(context.join("config.toml"), "plugins = []").unwrap();
        let resolved = loader.resolve("ctx", "c1");
        assert!(
            !resolved
                .config
                .plugins
                .iter()
                .any(|p| p.name == "personal" || p.name == "team")
        );
        std::fs::write(
            context.join("config.toml"),
            "plugins_merge = 'invalid'\nplugins = []",
        )
        .unwrap();
        let resolved = loader.resolve("ctx", "c1");
        assert_eq!(resolved.warnings.len(), 1);
        assert!(resolved.config.plugins.iter().any(|p| p.name == "personal"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn merge_tables_key_by_key_scalars_and_arrays_replace() {
        let mut base = val(r##"
            default_namespace = "default"
            default_resource = "pods"

            [aliases]
            dep = "deployments"

            [[plugins]]
            key = "g"
            name = "base-plugin"
            command = "true"

            [skin]
            name = "gruvbox-dark"
            [skin.colors]
            red = "#ff0000"
        "##);
        merge(
            &mut base,
            val(r##"
                default_namespace = "kube-system"

                [aliases]
                ks = "kustomizations"

                [[plugins]]
                key = "h"
                name = "override-plugin"
                command = "false"

                [skin]
                name = "catppuccin-latte"
                [skin.colors]
                blue = "#0000ff"
            "##),
        );
        let cfg: Config = base.try_into().unwrap();
        assert_eq!(cfg.default_namespace.as_deref(), Some("kube-system"));
        assert_eq!(cfg.skin.name.as_deref(), Some("catppuccin-latte"));
        assert_eq!(cfg.default_resource.as_deref(), Some("pods"));
        assert_eq!(cfg.aliases.len(), 2);
        assert_eq!(cfg.skin.colors.len(), 2);
        assert_eq!(cfg.plugins.len(), 1);
        assert_eq!(cfg.plugins[0].name, "override-plugin");
    }

    #[test]
    fn sanitize_maps_unsafe_chars_to_dashes() {
        assert_eq!(sanitize("prod-cluster_1.io"), "prod-cluster_1.io");
        assert_eq!(
            sanitize("arn:aws:eks:eu-west-1:123:cluster/prod"),
            "arn-aws-eks-eu-west-1-123-cluster-prod"
        );
        assert_eq!(sanitize(".."), "--");
        assert_eq!(sanitize(""), "-");
    }

    #[test]
    fn resolves_cluster_and_context_overrides() {
        let dir = std::env::temp_dir().join(format!("sofka-cfg-test-{}", std::process::id()));
        let ctx_dir = dir.join("clusters").join("prod-cluster").join("prod-ctx");
        std::fs::create_dir_all(&ctx_dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "default_namespace = \"default\"\n[aliases]\ndep = \"deployments\"\n[skin]\nname = \"gruvbox-dark\"\ncursor = \"tint\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("clusters")
                .join("prod-cluster")
                .join("config.toml"),
            "readonly = true\n[skin]\nname = \"catppuccin-latte\"\nbackground = true\n",
        )
        .unwrap();
        std::fs::write(
            ctx_dir.join("config.toml"),
            "default_namespace = \"prod\"\n[aliases]\nks = \"kustomizations\"\n",
        )
        .unwrap();

        let loader = ConfigLoader::from_dir(Some(dir.clone()));

        let plain = loader.resolve("dev-ctx", "dev-cluster");
        assert!(plain.warnings.is_empty());
        assert_eq!(plain.config.default_namespace.as_deref(), Some("default"));
        assert_eq!(plain.config.skin.name.as_deref(), Some("gruvbox-dark"));
        assert_eq!(plain.config.skin.cursor.as_deref(), Some("tint"));
        assert_eq!(plain.skin_override, None);
        assert!(!plain.config.readonly);

        let prod = loader.resolve("prod-ctx", "prod-cluster");
        assert!(prod.warnings.is_empty());
        assert_eq!(prod.config.default_namespace.as_deref(), Some("prod"));
        assert!(prod.config.skin.background);
        assert_eq!(prod.config.skin.cursor.as_deref(), Some("tint"));
        assert_eq!(prod.config.aliases.len(), 2);
        assert_eq!(prod.skin_override.as_deref(), Some("catppuccin-latte"));
        assert!(prod.config.readonly);

        let bare = loader.resolve("prod-ctx", "");
        assert_eq!(bare.config.default_namespace.as_deref(), Some("default"));
        assert_eq!(bare.skin_override, None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reload_swaps_base_and_rejects_invalid_with_precise_errors() {
        let dir =
            std::env::temp_dir().join(format!("sofka-cfg-reload-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        std::fs::write(&path, "default_namespace = \"one\"\n").unwrap();
        let loader = ConfigLoader::from_dir(Some(dir.clone()));
        assert!(loader.has_base());
        assert_eq!(loader.base_path(), Some(path.clone()));

        std::fs::write(&path, "default_namespace = \"two\"\n").unwrap();
        let loader = loader.reload().unwrap();
        let r = loader.resolve("", "");
        assert_eq!(r.config.default_namespace.as_deref(), Some("two"));

        std::fs::write(&path, "readonly = \"yes\"\n").unwrap();
        let err = loader.reload().err().unwrap();
        assert!(err.contains("config.toml"), "{err}");
        assert!(err.contains("readonly"), "{err}");
        assert!(err.contains("expected a boolean"), "{err}");

        std::fs::write(&path, "not toml [[[").unwrap();
        assert!(loader.reload().err().unwrap().contains("config.toml"));
        assert_eq!(file_state(&path), "invalid - skipped");

        std::fs::remove_file(&path).unwrap();
        let loader = loader.reload().unwrap();
        assert!(!loader.has_base());
        assert_eq!(file_state(&path), "absent");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn override_paths_follow_cluster_then_context() {
        let dir = PathBuf::from("/tmp/sofka-nowhere");
        let loader = ConfigLoader::from_dir(Some(dir.clone()));
        assert_eq!(
            loader.override_paths("prod-ctx", "prod-cluster"),
            vec![
                dir.join("clusters")
                    .join("prod-cluster")
                    .join("config.toml"),
                dir.join("clusters")
                    .join("prod-cluster")
                    .join("prod-ctx")
                    .join("config.toml"),
            ]
        );
        assert!(loader.override_paths("ctx", "").is_empty());
        assert_eq!(loader.override_paths("", "c1").len(), 1);
    }

    #[test]
    fn malformed_override_warns_and_is_skipped() {
        let dir = std::env::temp_dir().join(format!("sofka-cfg-bad-test-{}", std::process::id()));
        let cluster_dir = dir.join("clusters").join("c1");
        std::fs::create_dir_all(&cluster_dir).unwrap();
        std::fs::write(dir.join("config.toml"), "default_namespace = \"base\"\n").unwrap();
        std::fs::write(cluster_dir.join("config.toml"), "not valid toml [[[").unwrap();

        let loader = ConfigLoader::from_dir(Some(dir.clone()));
        let r = loader.resolve("ctx", "c1");
        assert_eq!(r.warnings.len(), 1);
        assert_eq!(r.config.default_namespace.as_deref(), Some("base"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dropins_merge_in_name_order_before_cluster_overrides() {
        let dir =
            std::env::temp_dir().join(format!("sofka-cfg-dropin-test-{}", std::process::id()));
        let dropin_dir = dir.join("conf.d");
        let cluster_dir = dir.join("clusters").join("c1");
        std::fs::create_dir_all(&dropin_dir).unwrap();
        std::fs::create_dir_all(&cluster_dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "default_namespace = \"base\"\nreadonly = false\n[aliases]\npo = \"pods\"\n",
        )
        .unwrap();
        std::fs::write(
            dropin_dir.join("20-personal.toml"),
            "default_namespace = \"personal\"\n[aliases]\ndep = \"deployments\"\n",
        )
        .unwrap();
        std::fs::write(
            dropin_dir.join("10-team.yaml"),
            "default_namespace: team\nreadonly: true\naliases:\n  svc: services\n",
        )
        .unwrap();
        std::fs::write(dropin_dir.join("30-broken.yml"), "aliases: [unclosed\n").unwrap();
        std::fs::write(dropin_dir.join("40-typed.toml"), "readonly = \"yes\"\n").unwrap();
        std::fs::write(dropin_dir.join("README.md"), "ignored\n").unwrap();
        std::fs::write(cluster_dir.join("config.toml"), "readonly = false\n").unwrap();

        let loader = ConfigLoader::from_dir(Some(dir.clone()));
        assert_eq!(
            loader.dropin_paths(),
            vec![
                dropin_dir.join("10-team.yaml"),
                dropin_dir.join("20-personal.toml"),
                dropin_dir.join("30-broken.yml"),
                dropin_dir.join("40-typed.toml"),
            ]
        );
        assert_eq!(
            dropin_state(&dropin_dir.join("40-typed.toml")),
            "invalid - skipped"
        );

        let r = loader.resolve("", "");
        assert_eq!(r.config.default_namespace.as_deref(), Some("personal"));
        assert!(r.config.readonly);
        for (alias, kind) in [("po", "pods"), ("svc", "services"), ("dep", "deployments")] {
            assert_eq!(r.config.aliases.get(alias).map(String::as_str), Some(kind));
        }
        assert_eq!(r.warnings.len(), 2, "{:?}", r.warnings);
        assert!(r.warnings[0].contains("30-broken.yml"), "{}", r.warnings[0]);
        assert!(r.warnings[1].contains("40-typed.toml"), "{}", r.warnings[1]);
        assert!(r.warnings[1].contains("readonly"), "{}", r.warnings[1]);

        let r = loader.resolve("ctx", "c1");
        assert!(!r.config.readonly, "cluster override wins over drop-ins");
        assert_eq!(r.config.default_namespace.as_deref(), Some("personal"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_empty_xdg_config_home_falls_back_instead_of_going_relative() {
        let dir = |sofka: Option<&str>, xdg: Option<&str>, home: Option<&str>| {
            config_dir_from(
                sofka.map(Into::into),
                xdg.map(Into::into),
                home.map(Into::into),
            )
        };
        assert_eq!(
            dir(Some("/custom/sofka"), Some("/xdg"), Some("/home/a")),
            Some(PathBuf::from("/custom/sofka"))
        );
        assert_eq!(
            dir(Some(""), Some("/xdg"), Some("/home/a")),
            Some(PathBuf::from("/xdg/sofka"))
        );
        assert_eq!(
            dir(None, Some("/xdg"), Some("/home/a")),
            Some(PathBuf::from("/xdg/sofka"))
        );
        assert_eq!(
            dir(None, Some(""), Some("/home/a")),
            Some(PathBuf::from("/home/a/.config/sofka"))
        );
        assert_eq!(dir(None, None, Some("")), None);
        assert_eq!(dir(None, Some(""), None), None);
        assert_eq!(dir(Some(""), Some(""), None), None);
    }

    #[test]
    fn xdg_dirs_parse_in_preference_order_with_defaults_and_dedup() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let abs = |s: &str| {
            if cfg!(windows) {
                format!("C:\\{s}")
            } else {
                format!("/{s}")
            }
        };
        let a = abs("a");
        let b = abs("b");
        let c = abs("c");
        let raw = format!("{a}{sep}{sep}relative/path{sep}{b}{sep}{a}{sep}{c}");
        assert_eq!(
            xdg_dirs_from(Some(raw.into()), &["/default"]),
            vec![
                PathBuf::from(&a).join("sofka"),
                PathBuf::from(&b).join("sofka"),
                PathBuf::from(&c).join("sofka"),
            ]
        );
        assert_eq!(
            xdg_dirs_from(None, &["/etc/xdg"]),
            vec![PathBuf::from("/etc/xdg/sofka")]
        );
        assert_eq!(
            xdg_dirs_from(Some("".into()), &["/usr/local/share", "/usr/share"]),
            vec![
                PathBuf::from("/usr/local/share/sofka"),
                PathBuf::from("/usr/share/sofka"),
            ]
        );
        assert_eq!(
            xdg_dirs_from(Some("rel/one".into()), &["/etc/xdg"]),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn xdg_data_and_config_dirs_layer_in_reverse_preference_order_before_user_config() {
        let root = std::env::temp_dir().join(format!("sofka-xdg-layering-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let data_high = root.join("data-high/sofka");
        let data_low = root.join("data-low/sofka");
        let cfg_high = root.join("cfg-high/sofka");
        let cfg_low = root.join("cfg-low/sofka");
        let user = root.join("user/sofka");

        for dir in [&data_high, &data_low, &cfg_high, &cfg_low, &user] {
            std::fs::create_dir_all(dir.join("conf.d")).unwrap();
        }

        std::fs::write(
            data_low.join("conf.d/10-base.yaml"),
            "default_namespace: data-low\nplugins:\n  - name: low-plugin\n    palette: low-plugin\n    command: echo\n  - name: shared\n    palette: shared\n    command: from-data-low\n",
        )
        .unwrap();
        std::fs::write(
            data_high.join("conf.d/10-cluster.yaml"),
            "plugins_merge: name\ndefault_namespace: data-high\nplugins:\n  - name: high-plugin\n    palette: high-plugin\n    command: echo\n  - name: shared\n    palette: shared\n    command: from-data-high\n",
        )
        .unwrap();
        std::fs::write(
            cfg_low.join("conf.d/10-sys.toml"),
            "default_namespace = \"cfg-low\"\n[aliases]\nsys = \"deployments\"\n",
        )
        .unwrap();
        std::fs::write(
            cfg_high.join("conf.d/10-sys.toml"),
            "default_namespace = \"cfg-high\"\n",
        )
        .unwrap();
        std::fs::write(
            user.join("config.toml"),
            "default_namespace = \"user-base\"\n[skin]\nname = \"nord\"\n",
        )
        .unwrap();
        std::fs::write(
            user.join("conf.d/10-personal.toml"),
            "plugins_merge = \"name\"\n[[plugins]]\nname = \"personal\"\npalette = \"personal\"\ncommand = \"echo\"\n",
        )
        .unwrap();

        let loader = ConfigLoader::from_dirs(
            Some(user.clone()),
            vec![cfg_high.clone(), cfg_low.clone()],
            vec![data_high.clone(), data_low.clone()],
        );

        assert_eq!(
            loader.xdg_dropin_paths(),
            vec![
                data_low.join("conf.d/10-base.yaml"),
                data_high.join("conf.d/10-cluster.yaml"),
                cfg_low.join("conf.d/10-sys.toml"),
                cfg_high.join("conf.d/10-sys.toml"),
            ]
        );

        let r = loader.resolve("", "");
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(r.config.default_namespace.as_deref(), Some("user-base"));
        assert_eq!(r.config.skin.name.as_deref(), Some("nord"));
        assert_eq!(
            r.config.aliases.get("sys").map(String::as_str),
            Some("deployments")
        );
        assert!(r.config.plugins.iter().any(|p| p.name == "low-plugin"));
        assert!(r.config.plugins.iter().any(|p| p.name == "high-plugin"));
        assert!(r.config.plugins.iter().any(|p| p.name == "personal"));
        let shared = r
            .config
            .plugins
            .iter()
            .find(|p| p.name == "shared")
            .unwrap();
        assert_eq!(
            shared.command, "from-data-high",
            "higher-precedence XDG_DATA_DIRS entry wins"
        );

        let xdg_only = ConfigLoader::from_dirs(
            None,
            vec![cfg_high.clone(), cfg_low.clone()],
            vec![data_high.clone(), data_low.clone()],
        );
        let reloaded = xdg_only.reload().unwrap();
        let r2 = reloaded.resolve("", "");
        assert_eq!(r2.config.default_namespace.as_deref(), Some("cfg-high"));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn xdg_data_dirs_discover_plugin_packages_with_user_precedence() {
        let root = std::env::temp_dir().join(format!("sofka-xdg-plugins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let user = root.join("user/sofka");
        let data_high = root.join("data-high/sofka");
        let data_low = root.join("data-low/sofka");

        let write_pkg = |base: &Path, id: &str, name: &str, palette: &str, cmd: &str| {
            let pkg = base.join("plugins").join(id);
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(
                pkg.join("plugin.toml"),
                format!(
                    "schema_version = 2\n\n[[commands]]\nname = \"{name}\"\npalette = \"{palette}\"\ncommand = \"{cmd}\"\nscopes = [\"pods\"]\noutput = \"report\"\n"
                ),
            )
            .unwrap();
        };

        write_pkg(&user, "user-pkg", "User Pkg", "user-pkg", "echo");
        write_pkg(&user, "override-me", "Override Me", "override-me", "echo");
        write_pkg(
            &data_high,
            "override-me",
            "Override Me",
            "override-me",
            "true",
        );
        write_pkg(&data_high, "shared-pkg", "Shared Pkg", "shared-pkg", "echo");
        write_pkg(&data_low, "shared-pkg", "Shared Pkg", "shared-pkg", "true");
        write_pkg(&data_low, "low-pkg", "Low Pkg", "low-pkg", "echo");

        let loader = ConfigLoader::from_dirs(
            Some(user.clone()),
            Vec::new(),
            vec![data_high.clone(), data_low.clone(), user.clone()],
        );
        assert_eq!(
            loader.plugin_dirs(),
            vec![
                user.join("plugins"),
                data_high.join("plugins"),
                data_low.join("plugins"),
            ]
        );

        let r = loader.resolve("", "");
        let find = |name: &str| r.config.plugins.iter().find(|p| p.name == name);
        assert!(find("User Pkg").is_some());
        assert!(find("Low Pkg").is_some());
        assert_eq!(
            find("Override Me").unwrap().command,
            "echo",
            "user plugin package wins over XDG_DATA_DIRS"
        );
        assert_eq!(
            find("Shared Pkg").unwrap().command,
            "echo",
            "earlier XDG_DATA_DIRS package wins over later one"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn pvc_explore_warns_about_bad_quantities_and_inverted_ranges() {
        assert!(pvc_explore_warnings(&PvcExploreConfig::default()).is_empty());
        let cfg = PvcExploreConfig {
            cpu_request: "2".into(),
            cpu_limit: "500m".into(),
            memory_limit: "lots".into(),
            ..Default::default()
        };
        let warnings = pvc_explore_warnings(&cfg);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("memory_limit \"lots\""),
            "{warnings:?}"
        );
        assert!(
            warnings[1].contains("cpu_request \"2\" is above"),
            "{warnings:?}"
        );
    }

    #[test]
    fn pvc_explore_resources_take_only_kubernetes_quantity_syntax() {
        for good in [
            "100m", "64Mi", "1", "1.5", ".5", "2e3", "1E-2", "1Gi", "500k",
        ] {
            assert!(resource_quantity(good).is_some(), "{good}");
        }
        for bad in [
            "-1", "0", "NaN", "inf", "1 Mi", "1mi", "+1", "1.2.3", "Mi", "1e",
        ] {
            assert!(resource_quantity(bad).is_none(), "{bad}");
            let cfg = PvcExploreConfig {
                memory_limit: bad.into(),
                ..Default::default()
            };
            assert!(cfg.resources()["limits"].get("memory").is_none(), "{bad}");
            let warnings = pvc_explore_warnings(&cfg);
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("not a positive quantity")),
                "{bad}: {warnings:?}"
            );
        }
    }

    #[test]
    fn context_badge_needs_a_label_and_a_known_color() {
        let badge = |text: &str| {
            toml::from_str::<Config>(text)
                .unwrap()
                .context_badge
                .compile()
        };
        assert_eq!(badge(""), (None, Vec::new()));
        assert_eq!(
            badge("[context_badge]\nlabel = \" prod\\n eu \"\ncolor = ' Red '"),
            (
                Some(ContextBadge {
                    label: "prod eu".into(),
                    color: Some("red".into()),
                }),
                Vec::new()
            )
        );
        assert_eq!(
            badge("[context_badge]\ncolor = 'red'"),
            (
                None,
                vec!["context_badge: color needs a label; no badge shown".to_string()]
            )
        );
        assert_eq!(
            badge("[context_badge]\nlabel = '  '\ncolor = 'red'"),
            (
                None,
                vec!["context_badge: label is empty; no badge shown".to_string()]
            )
        );
        let (shown, warnings) = badge("[context_badge]\nlabel = 'prod'\ncolor = 'crimson'");
        assert_eq!(
            shown,
            Some(ContextBadge {
                label: "prod".into(),
                color: None,
            })
        );
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("unknown color 'crimson'"),
            "{warnings:?}"
        );
    }

    #[test]
    fn context_badges_merge_every_layer_per_context() {
        let dir = std::env::temp_dir().join(format!("sofka-context-badges-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("config.toml", "[context_badge]\ncolor = 'blue'\n");
        write(
            "conf.d/10-badge.yaml",
            "context_badge:\n  label: everywhere\n",
        );
        write(
            "clusters/prod/config.yaml",
            "context_badge:\n  label: prod\n  color: red\n",
        );
        write(
            "clusters/prod/admin/config.toml",
            "[context_badge]\nlabel = 'prod admin'\n",
        );
        write(
            "clusters/prod/broken/config.toml",
            "readonly = 'yes'\n[context_badge]\nlabel = 'x'\n",
        );
        let loader = ConfigLoader {
            dir: Some(dir.clone()),
            ..Default::default()
        }
        .reload()
        .unwrap();
        let contexts = [
            ("admin", "prod"),
            ("view", "prod"),
            ("broken", "prod"),
            ("dev", ""),
        ]
        .map(|(context, cluster)| (context.to_string(), cluster.to_string()));
        let badges = loader.context_badges(&contexts);
        let shown = |context: &str| {
            let badge = &badges[context];
            (badge.label.as_str(), badge.color.as_deref())
        };
        assert_eq!(shown("admin"), ("prod admin", Some("red")));
        assert_eq!(shown("view"), ("prod", Some("red")));
        assert_eq!(
            shown("broken"),
            ("prod", Some("red")),
            "an invalid context override is skipped without dropping earlier layers"
        );
        assert_eq!(shown("dev"), ("everywhere", Some("blue")));
        for (context, cluster) in &contexts {
            let (badge, _) = loader
                .resolve_read_only(context, cluster)
                .config
                .context_badge
                .compile();
            assert_eq!(badge.as_ref(), badges.get(context), "{context}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_context_override_keeps_dropins_and_cluster_safety_without_leaking_skin() {
        let dir =
            std::env::temp_dir().join(format!("sofka-cfg-incremental-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dropin_dir = dir.join("conf.d");
        let cluster_dir = dir.join("clusters").join("prod");
        let context_dir = cluster_dir.join("admin");
        std::fs::create_dir_all(&dropin_dir).unwrap();
        std::fs::create_dir_all(&context_dir).unwrap();

        std::fs::write(
            dir.join("config.toml"),
            "default_namespace = \"base\"\nreadonly = false\n[skin]\nname = \"catppuccin-mocha\"\n",
        )
        .unwrap();
        std::fs::write(
            dropin_dir.join("10-safety.toml"),
            "[aliases]\nks = \"kustomizations\"\n[[guardrails]]\nactions = [\"delete\"]\ndeny = true\n",
        )
        .unwrap();
        std::fs::write(
            cluster_dir.join("config.toml"),
            "readonly = true\n[skin]\nname = \"gruvbox-dark\"\n",
        )
        .unwrap();
        let bad_context = context_dir.join("config.toml");
        let bad_text =
            "readonly = \"yes\"\n[skin]\nname = \"nord\"\n[keys]\npalette_next = \"ctrl-n\"\n";
        std::fs::write(&bad_context, bad_text).unwrap();

        let loader = ConfigLoader {
            dir: Some(dir.clone()),
            ..Default::default()
        }
        .reload()
        .unwrap();
        let resolved = loader.resolve("admin", "prod");

        assert!(
            resolved.config.readonly,
            "cluster readonly=true must survive a bad context override"
        );
        assert_eq!(
            resolved.config.guardrails.len(),
            1,
            "drop-in guardrails must survive a bad context override"
        );
        assert!(resolved.config.guardrails[0].deny);
        assert_eq!(
            resolved.config.aliases.get("ks").map(String::as_str),
            Some("kustomizations")
        );
        assert_eq!(
            resolved.skin_override.as_deref(),
            Some("gruvbox-dark"),
            "rejected override must not leak its [skin].name into overlay"
        );
        assert_eq!(
            resolved.warnings.len(),
            1,
            "expected a single warning naming the bad override: {:?}",
            resolved.warnings
        );
        assert!(
            resolved.warnings[0].contains(&bad_context.display().to_string()),
            "{:?}",
            resolved.warnings
        );
        assert_eq!(
            std::fs::read_to_string(&bad_context).unwrap(),
            bad_text,
            "rejected override must not be migrated on disk"
        );
        assert!(!context_dir.join("config.toml.bak").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_defaults_and_toml_yaml_parsing() {
        let def = Config::default().preview;
        assert!(!def.enabled);
        assert_eq!(def.layout, PreviewLayout::Right);
        assert_eq!(def.mode, PreviewMode::Yaml);
        assert_eq!(def.min_width, 120);
        assert_eq!(def.percent, 45);
        assert_eq!(def.effective_percent(), 45);
        assert!(preview_warnings(&def).is_empty());

        for (layout_str, layout) in [
            ("right", PreviewLayout::Right),
            ("bottom", PreviewLayout::Bottom),
        ] {
            for (mode_str, mode) in [
                ("yaml", PreviewMode::Yaml),
                ("describe", PreviewMode::Describe),
                ("events", PreviewMode::Events),
                ("explain", PreviewMode::Explain),
            ] {
                let toml_text = format!(
                    "[preview]\nenabled = true\nlayout = \"{layout_str}\"\nmode = \"{mode_str}\"\nmin_width = 140\npercent = 35\n"
                );
                let yaml_text = format!(
                    "preview:\n  enabled: true\n  layout: {layout_str}\n  mode: {mode_str}\n  min_width: 140\n  percent: 35\n"
                );
                let from_toml: Config = toml::from_str(&toml_text).unwrap();
                let from_yaml: Config = parse_yaml(&yaml_text).unwrap();
                assert_eq!(from_toml.preview, from_yaml.preview);
                assert!(from_toml.preview.enabled);
                assert_eq!(from_toml.preview.layout, layout);
                assert_eq!(from_toml.preview.mode, mode);
                assert_eq!(from_toml.preview.min_width, 140);
                assert_eq!(from_toml.preview.percent, 35);
            }
        }

        assert!(toml::from_str::<Config>("[preview]\nlayout = 'left'").is_err());
        assert!(toml::from_str::<Config>("[preview]\nmode = 'logs'").is_err());
        assert!(parse_yaml("preview:\n  layout: left\n").is_err());
        assert!(parse_yaml("preview:\n  mode: logs\n").is_err());
    }

    #[test]
    fn preview_percent_clamps_and_warns_outside_bounds() {
        let low: Config = toml::from_str("[preview]\npercent = 10\n").unwrap();
        assert_eq!(low.preview.effective_percent(), PREVIEW_PERCENT_MIN);
        let low_warns = low.validation_warnings();
        assert_eq!(low_warns.len(), 1);
        assert!(low_warns[0].contains("clamped to 20"), "{low_warns:?}");

        let high: Config = toml::from_str("[preview]\npercent = 90\n").unwrap();
        assert_eq!(high.preview.effective_percent(), PREVIEW_PERCENT_MAX);
        let high_warns = high.validation_warnings();
        assert_eq!(high_warns.len(), 1);
        assert!(high_warns[0].contains("clamped to 70"), "{high_warns:?}");

        for valid in [20, 45, 70] {
            let cfg: Config = toml::from_str(&format!("[preview]\npercent = {valid}\n")).unwrap();
            assert_eq!(cfg.preview.effective_percent(), valid);
            assert!(cfg.validation_warnings().is_empty());
        }
    }

    #[test]
    fn preview_incremental_layer_validation_preserves_safety_controls() {
        let dir =
            std::env::temp_dir().join(format!("sofka-preview-layering-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };

        write(
            "config.toml",
            "readonly = true\n[preview]\nenabled = true\nlayout = 'bottom'\nmode = 'describe'\npercent = 40\n",
        );
        write(
            "clusters/prod/admin/config.toml",
            "readonly = false\n[preview]\nlayout = 'left'\n",
        );

        let loader = ConfigLoader::from_dir(Some(dir.clone()));
        let resolved = loader.resolve("admin", "prod");
        assert!(
            resolved.config.readonly,
            "invalid preview.layout in context override must not weaken base readonly=true"
        );
        assert!(resolved.config.preview.enabled);
        assert_eq!(resolved.config.preview.layout, PreviewLayout::Bottom);
        assert_eq!(resolved.config.preview.mode, PreviewMode::Describe);
        assert_eq!(resolved.config.preview.percent, 40);
        assert_eq!(resolved.warnings.len(), 1, "{:?}", resolved.warnings);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
