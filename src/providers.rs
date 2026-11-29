//! Optional external provider integrations.
//!
//! Providers are small, config-driven interfaces to observability backends
//! that launch from the currently selected Kubernetes object. The core stays
//! fully usable without any provider configured — a provider only adds ways
//! to look at data Kubernetes itself doesn't keep (log history beyond a pod's
//! lifetime, logs of deleted pods, whole-namespace searches).
//!
//! Log link providers (Cloud Logging, URL templates) live in [`link`]; they
//! open a web log UI instead of querying a backend.
//!
//! The first provider kind is a log backend:
//! [VictoriaLogs](https://docs.victoriametrics.com/victorialogs/), queried
//! over its HTTP API with LogsQL. Loki-style backends can slot in later
//! behind the same [`LogProvider`] surface.
//!
//! Zero configuration is the default path: with no `[providers.logs]`
//! section, pressing `L` [`discover`]s a VictoriaLogs `Service` in the
//! cluster by its well-known labels and reaches it through the Kubernetes
//! API server's service proxy — the ClusterIP itself isn't routable from a
//! workstation, and the proxy reuses the session's authentication. An
//! explicit config takes precedence:
//!
//! ```toml
//! [providers.logs]
//! type = "victorialogs"
//! url = "https://vlogs.example.com"  # omit to autodiscover in-cluster
//! lookback = "1h"        # how far back the initial query reaches
//! limit = 300            # lines fetched by the initial query
//!
//! [providers.logs.headers]
//! Authorization = "Bearer <token>"
//!
//! # Field names depend on the log shipper. Without this section they are
//! # detected from the backend's stream fields (vector, fluentd, fluent-bit,
//! # OpenTelemetry, and bare conventions are recognized).
//! [providers.logs.fields]
//! namespace = "kubernetes.pod_namespace"
//! pod = "kubernetes.pod_name"
//! container = "kubernetes.container_name"
//! ```
//!
//! Like every other config section, `[providers.logs]` participates in
//! per-cluster/per-context override files, so each cluster can point at its
//! own backend.

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use k8s_openapi::api::core::v1::{Service, ServicePort};
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, ListParams};
use serde_json::Value;

use crate::config::LogProviderConfig;

mod link;
pub use link::{LinkTarget, LogLink, selector as link_selector};

const DEFAULT_NAMESPACE_FIELD: &str = "kubernetes.pod_namespace";
const DEFAULT_POD_FIELD: &str = "kubernetes.pod_name";
const DEFAULT_CONTAINER_FIELD: &str = "kubernetes.container_name";
pub const DEFAULT_LOOKBACK: &str = "1h";
/// Lines fetched by the initial (backfill) query — mirrors the 300-line tail
/// the kubectl-API log view starts with.
const DEFAULT_LIMIT: usize = 300;
/// One-shot queries, discovery calls, and tail handshakes that take longer than
/// this are almost certainly stalled or scanning too broadly.
const QUERY_TIMEOUT_SECS: u64 = 30;
const CONNECT_TIMEOUT_SECS: u64 = 10;
const WRITE_TIMEOUT_SECS: u64 = 15;
/// Cap one-shot provider HTTP responses so a misconfigured or hostile backend
/// cannot exhaust memory.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Error responses only display a short snippet, so bound reads tightly.
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
/// Cap an unterminated line buffered on a live tail stream.
const MAX_TAIL_LINE_BYTES: usize = 1024 * 1024;

/// A compiled, validated log-provider configuration. Cheap to clone into
/// background tasks.
#[derive(Clone)]
pub struct LogProvider {
    transport: Transport,
    headers: Vec<(String, String)>,
    fields: Fields,
    /// Whether `fields` came from explicit config. When they didn't, the
    /// first use runs [`LogProvider::detect_fields`] against the backend,
    /// because shippers disagree on names (vector's `kubernetes.pod_name`
    /// vs fluent-bit's `kubernetes_pod_name`, …).
    fields_configured: bool,
    lookback_secs: i64,
    /// The configured lookback verbatim (`"1h"`), for titles and messages.
    pub lookback_label: String,
    limit: usize,
}

impl Default for LogProvider {
    /// The zero-config provider: everything at its default, transport and
    /// field names to be discovered in the cluster.
    fn default() -> Self {
        Self {
            transport: Transport::Auto,
            headers: Vec::new(),
            fields: Fields::default(),
            fields_configured: false,
            lookback_secs: 3600,
            lookback_label: DEFAULT_LOOKBACK.into(),
            limit: DEFAULT_LIMIT,
        }
    }
}

/// How the backend is reached.
#[derive(Clone)]
enum Transport {
    /// Straight HTTP(S) to a configured base URL (no trailing slash) — an
    /// ingress, a load balancer, or a local port-forward.
    Direct { url: String },
    /// Through the Kubernetes API server's service proxy
    /// (`/api/v1/namespaces/<ns>/services/<name>:<port>/proxy`), using the
    /// session's already-authenticated client. How discovered in-cluster
    /// services are reached: their ClusterIP isn't routable from a laptop.
    ServiceProxy {
        client: kube::Client,
        ns: String,
        service: String,
        port: i32,
    },
    /// Not yet known — [`discover`] resolves it to [`Transport::ServiceProxy`]
    /// on first use.
    Auto,
}

/// Log-record field names as ingested by the user's log shipper. Stream
/// fields in VictoriaLogs terms; the defaults match the vector/Kubernetes
/// setup documented by VictoriaLogs.
#[derive(Clone)]
struct Fields {
    namespace: String,
    pod: String,
    container: String,
}

impl Default for Fields {
    fn default() -> Self {
        Self {
            namespace: DEFAULT_NAMESPACE_FIELD.into(),
            pod: DEFAULT_POD_FIELD.into(),
            container: DEFAULT_CONTAINER_FIELD.into(),
        }
    }
}

/// A provider-logs request as derived from the selected row, before any
/// Kubernetes lookups. [`LogRequest::Selector`] still names a label selector;
/// the streaming task resolves it to concrete pods ([`LogScope::Pods`])
/// because a log backend only knows the fields that were ingested, and pod
/// labels usually aren't.
#[derive(Clone, Debug, PartialEq)]
pub enum LogRequest {
    Pod {
        ns: String,
        pod: String,
        container: Option<String>,
        /// Whether the pod has several containers (tags lines per container).
        multi_container: bool,
    },
    /// Pods of one workload/service, matched by its label selector.
    Selector {
        ns: String,
        labels: String,
    },
    Namespace {
        ns: String,
    },
}

/// What to query the backend for: a [`LogRequest`] after selector resolution.
#[derive(Clone, Debug, PartialEq)]
pub enum LogScope {
    Pod {
        ns: String,
        pod: String,
        container: Option<String>,
    },
    /// Concrete pods of one workload/service (resolved from its selector).
    Pods {
        ns: String,
        pods: Vec<String>,
    },
    Namespace {
        ns: String,
    },
}

/// How each rendered line is tagged, decided by what the scope covers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Prefix {
    /// Single container — no tag.
    None,
    /// One pod, several containers — `[container]`.
    Container,
    /// Several pods — `[pod:container]`.
    PodContainer,
}

/// One parsed log record from the backend.
#[derive(Debug, PartialEq)]
pub struct LogEntry {
    /// Raw RFC3339 `_time` as returned by the backend.
    pub time: String,
    /// `_time` in Unix nanoseconds, when it parsed. Used to de-duplicate the
    /// seam between the backfill query and the live tail.
    pub nanos: Option<i128>,
    pub msg: String,
    pub pod: String,
    pub container: String,
}

impl LogEntry {
    /// Render the entry as display lines (a multi-line message becomes one
    /// buffer line per physical line, like a streamed log would).
    pub fn lines(&self, prefix: Prefix, timestamps: bool) -> Vec<String> {
        let tag = match prefix {
            Prefix::None => String::new(),
            Prefix::Container if self.container.is_empty() => String::new(),
            Prefix::Container => format!("[{}] ", self.container),
            Prefix::PodContainer => match (self.pod.is_empty(), self.container.is_empty()) {
                (true, _) => String::new(),
                (false, true) => format!("[{}] ", self.pod),
                (false, false) => format!("[{}:{}] ", self.pod, self.container),
            },
        };
        let ts = if timestamps && !self.time.is_empty() {
            format!("{} ", self.time)
        } else {
            String::new()
        };
        self.msg
            .split('\n')
            .map(|part| format!("{tag}{ts}{part}"))
            .collect()
    }
}

/// Compile the raw `[providers.logs]` config into a ready-to-use provider.
/// Follows the [`crate::views::compile`] contract: problems become warnings,
/// never errors, and a section broken enough to be unusable yields `None`.
pub fn compile(cfg: Option<&LogProviderConfig>) -> (Option<LogProvider>, Vec<String>) {
    let Some(cfg) = cfg else {
        return (None, Vec::new());
    };
    let mut warnings = Vec::new();

    match cfg.kind.as_str() {
        "victorialogs" => {}
        // Link providers are compiled by [`compile_link`].
        "gcp" | "link" => return (None, warnings),
        "" => {
            warnings.push(format!(
                "providers.logs: missing `type` (expected {LOG_TYPES})"
            ));
            return (None, warnings);
        }
        other => {
            warnings.push(format!(
                "providers.logs: unsupported type {other:?} (expected {LOG_TYPES})"
            ));
            return (None, warnings);
        }
    }

    // An omitted/empty url means "find it in the cluster": the transport is
    // discovered on first use and reached through the API-server proxy.
    let url = cfg.url.trim().trim_end_matches('/').to_string();
    let transport = if url.is_empty() {
        Transport::Auto
    } else if url.starts_with("http://") || url.starts_with("https://") {
        Transport::Direct { url }
    } else {
        warnings.push(format!(
            "providers.logs: url {:?} must start with http:// or https:// (or be omitted for autodiscovery)",
            cfg.url
        ));
        return (None, warnings);
    };

    let lookback_label = cfg
        .lookback
        .clone()
        .unwrap_or_else(|| DEFAULT_LOOKBACK.into());
    let lookback_secs = match parse_lookback(&lookback_label) {
        Ok(secs) => secs,
        Err(e) => {
            warnings.push(format!("providers.logs: lookback: {e}"));
            return (None, warnings);
        }
    };

    let headers = compile_headers(
        "providers.logs",
        &cfg.headers,
        matches!(transport, Transport::Auto),
        &mut warnings,
    );

    let mut field = |name: &str, value: &Option<String>, default: &str| -> String {
        match value {
            None => default.into(),
            Some(v) if valid_field_name(v) => v.clone(),
            Some(v) => {
                warnings.push(format!(
                    "providers.logs: fields.{name} {v:?} has unsupported characters — using {default:?}"
                ));
                default.into()
            }
        }
    };
    let fields = Fields {
        namespace: field("namespace", &cfg.fields.namespace, DEFAULT_NAMESPACE_FIELD),
        pod: field("pod", &cfg.fields.pod, DEFAULT_POD_FIELD),
        container: field("container", &cfg.fields.container, DEFAULT_CONTAINER_FIELD),
    };

    // Any explicitly named field pins the whole mapping (the others fall to
    // the vector defaults); with none named, the mapping is detected against
    // the backend on first use.
    let fields_configured = cfg.fields.namespace.is_some()
        || cfg.fields.pod.is_some()
        || cfg.fields.container.is_some();

    let provider = LogProvider {
        transport,
        headers,
        fields,
        fields_configured,
        lookback_secs,
        lookback_label,
        limit: cfg.limit.unwrap_or(DEFAULT_LIMIT).max(1),
    };
    (Some(provider), warnings)
}

const LOG_TYPES: &str = "\"victorialogs\", \"gcp\", or \"link\"";

/// Compile a `type = "gcp"` or `type = "link"` `[providers.logs]` section into
/// a [`LogLink`]. Other types, and a missing section, yield `None` without a
/// warning; [`compile`] reports those.
pub fn compile_link(cfg: Option<&LogProviderConfig>) -> (Option<LogLink>, Vec<String>) {
    let Some(cfg) = cfg.filter(|cfg| matches!(cfg.kind.as_str(), "gcp" | "link")) else {
        return (None, Vec::new());
    };
    let lookback = cfg
        .lookback
        .clone()
        .unwrap_or_else(|| DEFAULT_LOOKBACK.into());
    let lookback_secs = match parse_lookback(&lookback) {
        Ok(secs) => secs,
        Err(e) => return (None, vec![format!("providers.logs: lookback: {e}")]),
    };
    if cfg.kind == "gcp" {
        return (Some(LogLink::Gcp { lookback_secs }), Vec::new());
    }
    let url = cfg.url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return (
            None,
            vec![format!(
                "providers.logs: type \"link\" needs a url template starting with http:// or https://, got {:?}",
                cfg.url
            )],
        );
    }
    let link = LogLink::Template {
        url: url.into(),
        lookback: lookback.trim().into(),
    };
    (Some(link), Vec::new())
}

/// Stream-field naming conventions of the common log shippers, as
/// `(namespace, pod, container)`. Ordered: the vector convention (the
/// VictoriaLogs-documented default) first, the bare fallback last.
const FIELD_CONVENTIONS: &[(&str, &str, &str)] = &[
    // vector (VictoriaLogs Kubernetes docs)
    (
        DEFAULT_NAMESPACE_FIELD,
        DEFAULT_POD_FIELD,
        DEFAULT_CONTAINER_FIELD,
    ),
    // fluentd kubernetes_metadata filter
    (
        "kubernetes.namespace_name",
        "kubernetes.pod_name",
        "kubernetes.container_name",
    ),
    // fluent-bit kubernetes filter, flattened
    (
        "kubernetes_namespace_name",
        "kubernetes_pod_name",
        "kubernetes_container_name",
    ),
    (
        "kubernetes_namespace",
        "kubernetes_pod_name",
        "kubernetes_container_name",
    ),
    // OpenTelemetry collector k8sattributes
    ("k8s.namespace.name", "k8s.pod.name", "k8s.container.name"),
    // promtail/alloy-style bare labels
    ("namespace", "pod", "container"),
];

/// Match the backend's stream-field names against the known shipper
/// conventions; all three fields must be present.
fn pick_fields(names: &std::collections::HashSet<String>) -> Option<Fields> {
    FIELD_CONVENTIONS
        .iter()
        .find(|(ns, pod, container)| {
            names.contains(*ns) && names.contains(*pod) && names.contains(*container)
        })
        .map(|(ns, pod, container)| Fields {
            namespace: (*ns).into(),
            pod: (*pod).into(),
            container: (*container).into(),
        })
}

/// Label selectors that identify a VictoriaLogs query endpoint across the
/// common install methods: the `victoria-logs-single` Helm chart, the cluster
/// chart (only its `vlselect` component serves queries), and the
/// VictoriaMetrics operator's log CRDs.
const DISCOVERY_SELECTORS: &[&str] = &[
    "app.kubernetes.io/name=victoria-logs-single",
    "app.kubernetes.io/name=victoria-logs-cluster,app.kubernetes.io/component=vlselect",
    "app.kubernetes.io/name=vlsingle",
    "app.kubernetes.io/name=vlselect",
    "app.kubernetes.io/name=vlogs",
];

fn is_sensitive_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("cookie")
        || crate::redact::is_credential_key(name)
}

fn compile_headers(
    section: &str,
    raw: &std::collections::HashMap<String, String>,
    auto_transport: bool,
    warnings: &mut Vec<String>,
) -> Vec<(String, String)> {
    let mut entries: Vec<(&String, &String)> = raw.iter().collect();
    entries.sort_by_key(|(a, _)| *a);
    let mut headers = Vec::new();
    for (name, value) in entries {
        let ok = http::header::HeaderName::try_from(name.as_str()).is_ok()
            && http::header::HeaderValue::try_from(value.as_str()).is_ok();
        if !ok {
            warnings.push(format!("{section}: invalid header {name:?} — skipped"));
            continue;
        }
        if auto_transport && is_sensitive_header(name) {
            warnings.push(format!(
                "{section}: header {name:?} is not forwarded to autodiscovered services — set `url` explicitly to send credentials"
            ));
            continue;
        }
        headers.push((name.clone(), value.clone()));
    }
    headers
}

/// Find a VictoriaLogs `Service` in the cluster and return `base` with its
/// transport resolved to the API-server proxy for that service. Scans every
/// well-known label selector so an identically labeled Service in another
/// namespace cannot silently hijack autodiscovery.
pub async fn discover(client: kube::Client, base: &LogProvider) -> Result<LogProvider, String> {
    let (ns, service, port) = discover_service(
        &client,
        DISCOVERY_SELECTORS,
        "VictoriaLogs",
        "logs",
        choose_log_port,
        "no VictoriaLogs service found in the cluster — set [providers.logs] url in config.toml",
    )
    .await?;
    let mut provider = base.clone();
    provider.headers.retain(|(k, _)| !is_sensitive_header(k));
    provider.transport = Transport::ServiceProxy {
        client,
        ns,
        service,
        port,
    };
    Ok(provider)
}

async fn discover_service<F>(
    client: &kube::Client,
    selectors: &[&str],
    kind: &str,
    section: &str,
    choose_port: F,
    not_found_msg: &str,
) -> Result<(String, String, i32), String>
where
    F: Fn(&[ServicePort]) -> Option<i32>,
{
    let api: Api<Service> = Api::all(client.clone());
    let fut = async {
        let mut namespaces = std::collections::BTreeSet::new();
        let mut chosen: Option<(String, String, i32)> = None;
        for selector in selectors {
            let list = api
                .list(&ListParams::default().labels(selector))
                .await
                .map_err(|e| format!("discovering {kind} services: {e}"))?
                .items;
            let selector_best = scan_usable_services(&list, &choose_port, &mut namespaces);
            if chosen.is_none() {
                chosen = selector_best;
            }
        }
        if namespaces.len() > 1 {
            let list: Vec<String> = namespaces.into_iter().collect();
            return Err(format!(
                "multiple {kind} services found across namespaces ({}) — set [providers.{section}] url in config.toml",
                list.join(", ")
            ));
        }
        chosen.ok_or_else(|| not_found_msg.to_string())
    };
    tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
        .await
        .map_err(|_| format!("discovering {kind} services timed out after {QUERY_TIMEOUT_SECS}s"))?
}

fn scan_usable_services<F>(
    services: &[Service],
    choose_port: &F,
    namespaces: &mut std::collections::BTreeSet<String>,
) -> Option<(String, String, i32)>
where
    F: Fn(&[ServicePort]) -> Option<i32>,
{
    let mut best: Option<(&str, &str, i32)> = None;
    for s in services {
        let Some(ports) = s.spec.as_ref().and_then(|spec| spec.ports.as_deref()) else {
            continue;
        };
        let Some(port) = choose_port(ports) else {
            continue;
        };
        let ns = s.metadata.namespace.as_deref().unwrap_or_default();
        let name = s.metadata.name.as_deref().unwrap_or_default();
        namespaces.insert(ns.to_string());
        let key = (ns, name);
        if best.is_none_or(|(b_ns, b_name, _)| key < (b_ns, b_name)) {
            best = Some((ns, name, port));
        }
    }
    best.map(|(ns, name, port)| (ns.to_string(), name.to_string(), port))
}

fn choose_log_port(ports: &[ServicePort]) -> Option<i32> {
    ports
        .iter()
        .find(|p| p.name.as_deref() == Some("http"))
        .or_else(|| ports.iter().find(|p| p.port == 9428))
        .or_else(|| ports.first())
        .map(|p| p.port)
}

fn choose_metrics_port(ports: &[ServicePort]) -> Option<i32> {
    ports
        .iter()
        .find(|p| p.name.as_deref() == Some("http"))
        .or_else(|| ports.iter().find(|p| matches!(p.port, 9090 | 8428 | 8429)))
        .or_else(|| ports.first())
        .map(|p| p.port)
}

#[cfg(any(test, feature = "bench"))]
fn pick_service_by_port<F>(
    services: &[Service],
    kind: &str,
    section: &str,
    choose_port: F,
) -> Result<Option<(String, String, i32)>, String>
where
    F: Fn(&[ServicePort]) -> Option<i32>,
{
    let mut namespaces = std::collections::BTreeSet::new();
    let chosen = scan_usable_services(services, &choose_port, &mut namespaces);
    if namespaces.len() > 1 {
        let list: Vec<String> = namespaces.into_iter().collect();
        return Err(format!(
            "multiple {kind} services found across namespaces ({}) — set [providers.{section}] url in config.toml",
            list.join(", ")
        ));
    }
    Ok(chosen)
}

/// The first (by namespace/name) service with a usable port within a single
/// namespace. Returns an error if matching services span multiple namespaces.
/// Ports named `http` win, then literal 9428 (the VictoriaLogs default), then
/// the first declared port.
#[cfg(any(test, feature = "bench"))]
fn pick_service(services: &[Service]) -> Result<Option<(String, String, i32)>, String> {
    pick_service_by_port(services, "VictoriaLogs", "logs", choose_log_port)
}

/// `"90s"` / `"15m"` / `"1h"` / `"2d"` / `"1w"`, compound (`"1h30m"`) and
/// decimal (`"1.5h"`, rounded half-up to whole seconds). Bare numbers are
/// seconds. Integer math throughout, so no float rounding.
pub(crate) fn parse_lookback(s: &str) -> Result<i64, String> {
    // shortcut: fraction digits past 18 are truncated, matters only for exact ties at 19+ digits.
    const SCALE: i128 = 1_000_000_000_000_000_000;
    let s = s.trim();
    let bad = || format!("{s:?} is not a duration like \"30m\", \"1h30m\" or \"1.5h\"");
    let too_large = || format!("{s:?} is too large");
    let digits_end = |t: &str| t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let mut rest = s;
    let (mut whole, mut frac) = (0i128, 0i128); // frac is in 1/SCALE seconds
    while !rest.is_empty() {
        let int_end = digits_end(rest);
        if int_end == 0 {
            return Err(bad());
        }
        let mut num_end = int_end;
        let mut frac_digits = "";
        if let Some(f) = rest[int_end..].strip_prefix('.') {
            let n = digits_end(f);
            if n == 0 {
                return Err(bad());
            }
            frac_digits = &f[..n];
            num_end += 1 + n;
        }
        let int: i128 = rest[..int_end].parse().map_err(|_| too_large())?;
        let after = &rest[num_end..];
        let unit_end = after
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(after.len());
        let unit = &after[..unit_end];
        let per_unit: i128 = match unit {
            "s" => 1,
            "m" => 60,
            "h" => 3600,
            "d" => 86_400,
            "w" => 604_800,
            // bare seconds only when the number is the whole input
            "" if rest.len() == s.len() && num_end == s.len() => 1,
            "" => {
                return Err(format!(
                    "{s:?} is missing a unit after {:?}",
                    &rest[..num_end]
                ));
            }
            _ => return Err(format!("{s:?} has unknown unit {unit:?} (use s/m/h/d/w)")),
        };
        let scaled: i128 = format!("{frac_digits:0<18.18}")
            .parse()
            .map_err(|_| bad())?;
        whole = int
            .checked_mul(per_unit)
            .and_then(|v| whole.checked_add(v))
            .ok_or_else(too_large)?;
        frac = scaled
            .checked_mul(per_unit)
            .and_then(|v| frac.checked_add(v))
            .ok_or_else(too_large)?;
        rest = &after[unit_end..];
    }
    let secs = whole
        .checked_add((frac + SCALE / 2) / SCALE)
        .and_then(|v| i64::try_from(v).ok())
        .ok_or_else(too_large)?;
    if secs <= 0 {
        return Err(format!("{s:?} must be a positive duration"));
    }
    Ok(secs)
}

/// LogsQL field names we emit unquoted into filters.
fn valid_field_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

/// Quote a value for a LogsQL exact-match filter.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl LogProvider {
    /// The LogsQL filter expression selecting `scope`, without pipes. Stream
    /// filters (`{...}`) keep the query on the narrow set of per-pod streams
    /// instead of scanning the whole time range.
    fn filter_expr(&self, scope: &LogScope) -> String {
        let f = &self.fields;
        match scope {
            LogScope::Pod {
                ns,
                pod,
                container: None,
            } => format!("{{{}={},{}={}}}", f.namespace, quote(ns), f.pod, quote(pod)),
            LogScope::Pod {
                ns,
                pod,
                container: Some(c),
            } => format!(
                "{{{}={},{}={},{}={}}}",
                f.namespace,
                quote(ns),
                f.pod,
                quote(pod),
                f.container,
                quote(c)
            ),
            LogScope::Pods { ns, pods } => {
                let list = pods.iter().map(|p| quote(p)).collect::<Vec<_>>().join(",");
                format!("{{{}={}}} {}:in({})", f.namespace, quote(ns), f.pod, list)
            }
            LogScope::Namespace { ns } => format!("{{{}={}}}", f.namespace, quote(ns)),
        }
    }

    /// Whether the transport still has to be [`discover`]ed in the cluster.
    pub fn needs_discovery(&self) -> bool {
        matches!(self.transport, Transport::Auto)
    }

    /// Change the lookback window (already validated via [`parse_lookback`]).
    pub fn set_lookback(&mut self, secs: i64, label: String) {
        self.lookback_secs = secs;
        self.lookback_label = label;
    }

    /// Whether the field mapping should be [`detect_fields`](Self::detect_fields)-ed
    /// before the first query (no explicit `[providers.logs.fields]`).
    pub fn needs_field_detection(&self) -> bool {
        !self.fields_configured
    }

    /// The active `namespace/pod/container` field names, for messages.
    pub fn field_names(&self) -> String {
        format!(
            "{}/{}/{}",
            self.fields.namespace, self.fields.pod, self.fields.container
        )
    }

    /// Ask the backend which stream fields exist and match them against the
    /// known shipper conventions. `Ok(Some)` returns a provider with the
    /// detected mapping pinned (so it won't re-detect); `Ok(None)` means no
    /// convention matched.
    pub async fn detect_fields(&self) -> Result<Option<LogProvider>, String> {
        let now = Timestamp::now();
        let start = Timestamp::from_second(now.as_second() - self.lookback_secs)
            .unwrap_or(Timestamp::UNIX_EPOCH);
        let params = [("query", "*"), ("start", &start.to_string())];
        let fut = self.fetch_text("/select/logsql/stream_field_names", &params);
        let text = tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
            .await
            .map_err(|_| format!("field detection timed out after {QUERY_TIMEOUT_SECS}s"))??;

        let names: std::collections::HashSet<String> = serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("field detection: unexpected response: {e}"))?
            .get("values")
            .and_then(Value::as_array)
            .map(|vals| {
                vals.iter()
                    .filter_map(|v| v.get("value").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        Ok(pick_fields(&names).map(|fields| {
            let mut p = self.clone();
            p.fields = fields;
            p.fields_configured = true;
            p
        }))
    }

    /// Where requests go, for titles and messages — the configured URL or the
    /// discovered service.
    pub fn location(&self) -> String {
        match &self.transport {
            Transport::Direct { url } => url.clone(),
            Transport::ServiceProxy {
                ns, service, port, ..
            } => format!("{ns}/{service}:{port} (API-server proxy)"),
            Transport::Auto => "(undiscovered)".into(),
        }
    }

    /// Fetch the most recent `limit` entries for `scope` within the lookback
    /// window, oldest first.
    pub async fn query(&self, scope: &LogScope) -> Result<Vec<LogEntry>, String> {
        let now = Timestamp::now();
        let start = Timestamp::from_second(now.as_second() - self.lookback_secs)
            .unwrap_or(Timestamp::UNIX_EPOCH);
        // `sort desc | limit N` is VictoriaLogs' top-N shape: the newest N
        // entries, cheaply. Reversed below so the buffer reads oldest-first.
        let query = format!(
            "{} | sort by (_time) desc | limit {}",
            self.filter_expr(scope),
            self.limit
        );
        let params = [
            ("query", query.as_str()),
            ("start", &start.to_string()),
            ("end", &now.to_string()),
        ];

        let fut = self.fetch_text("/select/logsql/query", &params);
        let text = tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
            .await
            .map_err(|_| format!("query timed out after {QUERY_TIMEOUT_SECS}s"))??;

        let mut entries: Vec<LogEntry> = text
            .lines()
            .filter_map(|l| parse_entry(l, &self.fields))
            .collect();
        entries.reverse();
        Ok(entries)
    }

    /// Open the live tail stream for `scope`. Entries arrive as the backend
    /// flushes them; poll with [`LogTail::next_entry`].
    pub async fn tail(&self, scope: &LogScope) -> Result<LogTail, String> {
        let query = self.filter_expr(scope);
        let params = [("query", query.as_str())];
        let connect = async {
            match &self.transport {
                Transport::Direct { url } => {
                    let resp = self
                        .post_direct(url, "/select/logsql/tail", &params)
                        .await?;
                    let status = resp.status();
                    if !status.is_success() {
                        let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                        return Err(http_error(status, &body));
                    }
                    Ok(TailSource::Http {
                        body: resp.into_body(),
                        buf: Vec::new(),
                    })
                }
                Transport::ServiceProxy { client, .. } => {
                    let req = self.proxy_request("/select/logsql/tail", &params)?;
                    let resp = client
                        .send(req.map(kube::client::Body::from))
                        .await
                        .map_err(|e| format!("{}: {e}", self.location()))?;
                    let status = resp.status();
                    if !status.is_success() {
                        let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                        return Err(format!(
                            "{}: {}",
                            self.location(),
                            http_error(status, &body)
                        ));
                    }
                    Ok(TailSource::Proxy {
                        body: resp.into_body(),
                        buf: Vec::new(),
                    })
                }
                Transport::Auto => Err("provider not discovered yet".into()),
            }
        };
        let source =
            tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), connect)
                .await
                .map_err(|_| format!("tail timed out after {QUERY_TIMEOUT_SECS}s"))??;
        Ok(LogTail {
            source,
            pending: std::collections::VecDeque::new(),
            fields: self.fields.clone(),
        })
    }

    /// One-shot POST returning the whole response body as text.
    async fn fetch_text(&self, path: &str, params: &[(&str, &str)]) -> Result<String, String> {
        match &self.transport {
            Transport::Direct { url } => {
                let resp = self.post_direct(url, path, params).await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                    return Err(http_error(status, &body));
                }
                let body = read_bounded_body(resp.into_body(), MAX_RESPONSE_BYTES).await?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            Transport::ServiceProxy { client, .. } => {
                let req = self.proxy_request(path, params)?;
                let resp = client
                    .send(req.map(kube::client::Body::from))
                    .await
                    .map_err(|e| format!("{}: {e}", self.location()))?;
                let status = resp.status();
                if !status.is_success() {
                    let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                    return Err(format!(
                        "{}: {}",
                        self.location(),
                        http_error(status, &body)
                    ));
                }
                let body = read_bounded_body(resp.into_body(), MAX_RESPONSE_BYTES)
                    .await
                    .map_err(|e| format!("{}: {e}", self.location()))?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            Transport::Auto => Err("provider not discovered yet".into()),
        }
    }

    /// Direct-transport POST via the shared process-wide hyper client.
    async fn post_direct(
        &self,
        base: &str,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<hyper::Response<hyper::body::Incoming>, String> {
        let client = direct_client()?;
        let url = format!("{base}{path}");
        let mut req = hyper::Request::post(&url).header(
            http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        );
        for (name, value) in &self.headers {
            req = req.header(name.as_str(), value.as_str());
        }
        let req = req
            .body(Full::new(Bytes::from(form_body(params))))
            .map_err(|e| format!("building request: {e}"))?;
        client.request(req).await.map_err(|e| format!("{url}: {e}"))
    }

    /// Build a POST request for the API-server service proxy (a path-only
    /// URI: the kube client resolves it against the cluster's base URL and
    /// injects authentication). Sensitive credential headers are never
    /// forwarded to an autodiscovered in-cluster service.
    fn proxy_request(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<http::Request<Vec<u8>>, String> {
        let Transport::ServiceProxy {
            ns, service, port, ..
        } = &self.transport
        else {
            return Err("provider not discovered yet".into());
        };
        let uri = format!("/api/v1/namespaces/{ns}/services/{service}:{port}/proxy{path}");
        let mut req = http::Request::post(uri).header(
            http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        );
        for (name, value) in &self.headers {
            if is_sensitive_header(name) {
                continue;
            }
            req = req.header(name.as_str(), value.as_str());
        }
        req.body(form_body(params).into_bytes())
            .map_err(|e| format!("building request: {e}"))
    }
}

type DirectHttpClient = hyper_util::client::legacy::Client<
    hyper_timeout::TimeoutConnector<
        hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    >,
    Full<Bytes>,
>;

/// The hyper client for direct-transport requests, built once per process.
/// `with_native_roots()` reads and parses the system root store from disk —
/// per request that dwarfed the request itself — and one client also pools
/// connections across the burst of queries right-sizing sends.
fn direct_client() -> Result<DirectHttpClient, String> {
    static CLIENT: std::sync::OnceLock<Result<DirectHttpClient, String>> =
        std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let https = hyper_rustls::HttpsConnectorBuilder::new()
                .with_native_roots()
                .map_err(|e| format!("loading system TLS roots: {e}"))?
                .https_or_http()
                .enable_http1()
                .build();
            let mut connector = hyper_timeout::TimeoutConnector::new(https);
            connector
                .set_connect_timeout(Some(std::time::Duration::from_secs(CONNECT_TIMEOUT_SECS)));
            connector.set_write_timeout(Some(std::time::Duration::from_secs(WRITE_TIMEOUT_SECS)));
            Ok(
                hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                    .build(connector),
            )
        })
        .clone()
}

/// Read an HTTP body up to `limit` bytes, returning an error if the response
/// exceeds the cap.
async fn read_bounded_body<B>(mut body: B, limit: usize) -> Result<Vec<u8>, String>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| format!("reading response: {e}"))?;
        if let Some(data) = frame.data_ref() {
            if out.len().saturating_add(data.len()) > limit {
                return Err(format!("response exceeded {limit} byte limit"));
            }
            out.extend_from_slice(data);
        }
    }
    Ok(out)
}

/// Read at most `limit` bytes of an error body, stopping early rather than
/// failing if the server sends a large error page.
async fn read_error_body<B>(mut body: B, limit: usize) -> Vec<u8>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
{
    let mut out = Vec::new();
    while out.len() < limit {
        let Some(Ok(frame)) = body.frame().await else {
            break;
        };
        if let Some(data) = frame.data_ref() {
            let take = data.len().min(limit - out.len());
            out.extend_from_slice(&data[..take]);
        }
    }
    out
}

/// Form-urlencode `params`. Scoped helper: the serializer holds a non-`Send`
/// encoder, so it must never be held across an await.
fn form_body(params: &[(&str, &str)]) -> String {
    let mut form = form_urlencoded::Serializer::new(String::new());
    for (k, v) in params {
        form.append_pair(k, v);
    }
    form.finish()
}

fn http_error(status: http::StatusCode, body: &[u8]) -> String {
    let detail: String = String::from_utf8_lossy(body)
        .trim()
        .chars()
        .take(200)
        .collect();
    if detail.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {detail}")
    }
}

/// A live `/select/logsql/tail` stream: a long-lived HTTP body of JSON lines,
/// buffered so a record split across chunks stays whole.
pub struct LogTail {
    source: TailSource,
    pending: std::collections::VecDeque<LogEntry>,
    fields: Fields,
}

enum TailSource {
    /// Direct transport: raw hyper body, split into bounded lines here.
    Http {
        body: hyper::body::Incoming,
        buf: Vec<u8>,
    },
    /// API-server proxy transport: kube response body, split into bounded lines.
    Proxy {
        body: kube::client::Body,
        buf: Vec<u8>,
    },
}

impl LogTail {
    /// The next entry, `Ok(None)` when the backend closes the stream.
    /// Cancel-safe (usable in `select!`): dropping the future mid-poll only
    /// leaves partial data buffered for the next call.
    pub async fn next_entry(&mut self) -> Result<Option<LogEntry>, String> {
        loop {
            if let Some(e) = self.pending.pop_front() {
                return Ok(Some(e));
            }
            let eof = match &mut self.source {
                TailSource::Http { body, buf } => {
                    read_tail_frame(body, buf, &self.fields, &mut self.pending).await?
                }
                TailSource::Proxy { body, buf } => {
                    read_tail_frame(body, buf, &self.fields, &mut self.pending).await?
                }
            };
            if let Some(e) = self.pending.pop_front() {
                return Ok(Some(e));
            }
            if eof {
                return Ok(None);
            }
        }
    }
}

/// Read one frame from a tail response body, parsing any complete `\n`-delimited
/// lines into `pending` while enforcing [`MAX_TAIL_LINE_BYTES`]. Returns `Ok(true)`
/// on EOF (after parsing any trailing partial line).
async fn read_tail_frame<B>(
    body: &mut B,
    buf: &mut Vec<u8>,
    fields: &Fields,
    pending: &mut std::collections::VecDeque<LogEntry>,
) -> Result<bool, String>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    match body.frame().await {
        None => {
            let rest = std::mem::take(buf);
            if let Ok(line) = std::str::from_utf8(&rest)
                && let Some(entry) = parse_entry(line.trim(), fields)
            {
                pending.push_back(entry);
            }
            Ok(true)
        }
        Some(Err(e)) => Err(e.to_string()),
        Some(Ok(frame)) => {
            if let Some(data) = frame.data_ref() {
                consume_tail_chunk(buf, data, MAX_TAIL_LINE_BYTES, fields, pending)?;
            }
            Ok(false)
        }
    }
}

/// Append a chunk to the line buffer, emitting complete `\n`-terminated lines
/// into `pending` and rejecting any single line longer than `limit` bytes.
fn consume_tail_chunk(
    buf: &mut Vec<u8>,
    mut data: &[u8],
    limit: usize,
    fields: &Fields,
    pending: &mut std::collections::VecDeque<LogEntry>,
) -> Result<(), String> {
    while let Some(nl) = memchr::memchr(b'\n', data) {
        let piece = &data[..nl];
        if buf.len().saturating_add(piece.len()) > limit {
            return Err(format!("tail line exceeded {limit} byte limit"));
        }
        if buf.is_empty() {
            let line = String::from_utf8_lossy(piece);
            if !line.trim().is_empty()
                && let Some(entry) = parse_entry(&line, fields)
            {
                pending.push_back(entry);
            }
        } else {
            buf.extend_from_slice(piece);
            let line = String::from_utf8_lossy(buf);
            if !line.trim().is_empty()
                && let Some(entry) = parse_entry(&line, fields)
            {
                pending.push_back(entry);
            }
            buf.clear();
        }
        data = &data[nl + 1..];
    }
    if buf.len().saturating_add(data.len()) > limit {
        return Err(format!("tail line exceeded {limit} byte limit"));
    }
    buf.extend_from_slice(data);
    Ok(())
}

/// The record fields a [`LogEntry`] keeps that are not configurable — every
/// backend this speaks to names them this way.
const MSG_FIELD: &str = "_msg";
const TIME_FIELD: &str = "_time";

/// One record through the production parse, with the default field mapping —
/// the benches compare this against the `Value` DOM it replaced.
#[cfg(feature = "bench")]
pub fn bench_parse_entry(line: &str) -> Option<LogEntry> {
    parse_entry(line, &Fields::default())
}

/// Parse one JSON-line record into a [`LogEntry`] using the configured field
/// names. Records without a `_msg` (e.g. keep-alives) are dropped.
fn parse_entry(line: &str, fields: &Fields) -> Option<LogEntry> {
    use serde::de::DeserializeSeed;

    let mut de = serde_json::Deserializer::from_str(line);
    let entry = EntrySeed(fields).deserialize(&mut de).ok()??;
    // A record with trailing content is malformed; `from_str` rejected it too.
    de.end().ok()?;
    Some(entry)
}

/// Deserializes a record straight into a [`LogEntry`], keeping only the four
/// fields the entry retains and skipping every other one without building it.
///
/// The `serde_json::Value` DOM this replaces allocated a map entry, a key
/// `String` and a `Value` for every field the backend sent — ingestion
/// pipelines routinely send dozens — and then copied out the four that
/// survive. Two of the four names come from the runtime [`Fields`] config, so
/// this is a `DeserializeSeed` carrying them rather than a derived
/// `Deserialize` with fixed names.
struct EntrySeed<'a>(&'a Fields);

impl<'de> serde::de::DeserializeSeed<'de> for EntrySeed<'_> {
    /// `None` for a well-formed record that carries no `_msg`. A record that
    /// is not a JSON object fails to deserialize and is dropped by the caller.
    type Value = Option<LogEntry>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(EntryVisitor(self.0))
    }
}

struct EntryVisitor<'a>(&'a Fields);

impl<'de> serde::de::Visitor<'de> for EntryVisitor<'_> {
    type Value = Option<LogEntry>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a log record object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let (mut msg, mut time, mut pod, mut container) = (None, None, None, None);

        while let Some(key) = map.next_key::<RecordKey<'_>>()? {
            let key = key.0.as_ref();
            // Tested independently rather than as an `else if` chain: a config
            // that points two fields at one record field must fill both, which
            // is what indexing the DOM once per field used to do. Last
            // occurrence of a repeated key wins, as it did in the DOM.
            let (is_msg, is_time) = (key == MSG_FIELD, key == TIME_FIELD);
            let (is_pod, is_container) = (key == self.0.pod, key == self.0.container);
            if !(is_msg || is_time || is_pod || is_container) {
                map.next_value::<serde::de::IgnoredAny>()?;
                continue;
            }
            let value = map.next_value::<StringValue<'_>>()?.0;
            if is_msg {
                msg = value.clone();
            }
            if is_time {
                time = value.clone();
            }
            if is_pod {
                pod = value.clone();
            }
            if is_container {
                container = value;
            }
        }

        // No `_msg`, or a `_msg` that wasn't a string: not a log line.
        let Some(msg) = msg else {
            return Ok(None);
        };
        let time = time.map(std::borrow::Cow::into_owned).unwrap_or_default();
        let nanos = time.parse::<Timestamp>().ok().map(|t| t.as_nanosecond());
        Ok(Some(LogEntry {
            nanos,
            msg: msg.trim_end_matches('\n').to_string(),
            pod: pod.map(std::borrow::Cow::into_owned).unwrap_or_default(),
            container: container
                .map(std::borrow::Cow::into_owned)
                .unwrap_or_default(),
            time,
        }))
    }
}

/// A record field name, borrowed from the input when it carries no escapes.
struct RecordKey<'a>(std::borrow::Cow<'a, str>);

impl<'de> serde::Deserialize<'de> for RecordKey<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_str(RecordKeyVisitor)
    }
}

struct RecordKeyVisitor;

impl<'de> serde::de::Visitor<'de> for RecordKeyVisitor {
    type Value = RecordKey<'de>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a field name")
    }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
        Ok(RecordKey(std::borrow::Cow::Borrowed(v)))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(RecordKey(std::borrow::Cow::Owned(v.to_string())))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(RecordKey(std::borrow::Cow::Owned(v)))
    }
}

/// A field value, kept only when it is a JSON string and borrowed from the
/// input when it carries no escapes. Every other JSON type reads as absent —
/// the same conclusion `Value::as_str()` reached, without building the value
/// to reach it.
struct StringValue<'a>(Option<std::borrow::Cow<'a, str>>);

impl<'de> serde::Deserialize<'de> for StringValue<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(StringValueVisitor)
    }
}

struct StringValueVisitor;

impl<'de> serde::de::Visitor<'de> for StringValueVisitor {
    type Value = StringValue<'de>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
        Ok(StringValue(Some(std::borrow::Cow::Borrowed(v))))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(StringValue(Some(std::borrow::Cow::Owned(v.to_string()))))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(StringValue(Some(std::borrow::Cow::Owned(v))))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(StringValue(None))
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(StringValue(None))
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(StringValue(None))
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(StringValue(None))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(StringValue(None))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(StringValue(None))
    }

    // Nested containers still have to be walked to reach the next key, but
    // nothing inside them is built.
    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(StringValue(None))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        while map
            .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
            .is_some()
        {}
        Ok(StringValue(None))
    }
}

// ===== metrics provider (right-sizing) =====================================

/// Label selectors that identify a Prometheus-compatible query service across
/// common installs: the VictoriaMetrics k8s-stack / operator (`vmsingle`), the
/// single-node Helm chart, and kube-prometheus-stack Prometheus.
const METRICS_DISCOVERY_SELECTORS: &[&str] = &[
    "app.kubernetes.io/name=vmsingle",
    "app.kubernetes.io/name=victoria-metrics-single",
    "app.kubernetes.io/name=prometheus",
    "operated-prometheus=true",
];

pub const DEFAULT_METRICS_WINDOW: &str = "7d";
const DEFAULT_METRICS_STEP: &str = "5m";
const DEFAULT_HEADROOM: u32 = 15;

/// A compiled Prometheus-compatible metrics backend for `:rightsize`. Reaches
/// the query API at `/api/v1/query` over the same transports as the log
/// provider (direct URL or the API-server service proxy).
#[derive(Clone)]
pub struct MetricsProvider {
    transport: Transport,
    headers: Vec<(String, String)>,
    /// Quantile lookback (`"7d"`), verbatim for the PromQL and titles.
    pub window: String,
    /// Subquery resolution for the CPU `rate()` (`"5m"`).
    pub step: String,
    /// Percent headroom added over P95 for the suggested request.
    pub headroom: u32,
}

impl Default for MetricsProvider {
    fn default() -> Self {
        Self {
            transport: Transport::Auto,
            headers: Vec::new(),
            window: DEFAULT_METRICS_WINDOW.into(),
            step: DEFAULT_METRICS_STEP.into(),
            headroom: DEFAULT_HEADROOM,
        }
    }
}

/// Validate `[providers.metrics]` into a [`MetricsProvider`]. An omitted/empty
/// url means "autodiscover in-cluster" (resolved on first use). Accepts
/// `prometheus` and `victoriametrics` (the same query API).
pub fn compile_metrics(
    cfg: Option<&crate::config::MetricsProviderConfig>,
) -> (Option<MetricsProvider>, Vec<String>) {
    let Some(cfg) = cfg else {
        return (None, Vec::new());
    };
    let mut warnings = Vec::new();
    match cfg.kind.as_str() {
        "prometheus" | "victoriametrics" => {}
        "" => {
            warnings.push(
                "providers.metrics: missing `type` (expected \"prometheus\" or \"victoriametrics\")"
                    .into(),
            );
            return (None, warnings);
        }
        other => {
            warnings.push(format!(
                "providers.metrics: unsupported type {other:?} (expected \"prometheus\"/\"victoriametrics\")"
            ));
            return (None, warnings);
        }
    }

    let url = cfg.url.trim().trim_end_matches('/').to_string();
    let transport = if url.is_empty() {
        Transport::Auto
    } else if url.starts_with("http://") || url.starts_with("https://") {
        Transport::Direct { url }
    } else {
        warnings.push(format!(
            "providers.metrics: url {:?} must start with http:// or https:// (or be omitted for autodiscovery)",
            cfg.url
        ));
        return (None, warnings);
    };

    let window = cfg
        .window
        .clone()
        .unwrap_or_else(|| DEFAULT_METRICS_WINDOW.into());
    if let Err(e) = parse_lookback(&window) {
        warnings.push(format!("providers.metrics: window: {e}"));
        return (None, warnings);
    }
    let step = cfg
        .step
        .clone()
        .unwrap_or_else(|| DEFAULT_METRICS_STEP.into());
    if let Err(e) = parse_lookback(&step) {
        warnings.push(format!("providers.metrics: step: {e}"));
        return (None, warnings);
    }

    let headers = compile_headers(
        "providers.metrics",
        &cfg.headers,
        matches!(transport, Transport::Auto),
        &mut warnings,
    );

    (
        Some(MetricsProvider {
            transport,
            headers,
            window,
            step,
            headroom: cfg.headroom.unwrap_or(DEFAULT_HEADROOM),
        }),
        warnings,
    )
}

/// Find a Prometheus/VictoriaMetrics query `Service` and resolve `base`'s
/// transport to the API-server proxy for it.
pub async fn discover_metrics(
    client: kube::Client,
    base: &MetricsProvider,
) -> Result<MetricsProvider, String> {
    let (ns, service, port) = discover_service(
        &client,
        METRICS_DISCOVERY_SELECTORS,
        "Prometheus/VictoriaMetrics",
        "metrics",
        choose_metrics_port,
        "no Prometheus/VictoriaMetrics service found — set [providers.metrics] url in config.toml",
    )
    .await?;
    let mut provider = base.clone();
    provider.headers.retain(|(k, _)| !is_sensitive_header(k));
    provider.transport = Transport::ServiceProxy {
        client,
        ns,
        service,
        port,
    };
    Ok(provider)
}

/// First (by namespace/name) service with a usable port within a single
/// namespace, preferring `http`, then the well-known query ports (Prometheus
/// 9090, VM single 8428/8429). Returns an error if matching services span
/// multiple namespaces.
#[cfg(any(test, feature = "bench"))]
fn pick_metrics_service(services: &[Service]) -> Result<Option<(String, String, i32)>, String> {
    pick_service_by_port(
        services,
        "Prometheus/VictoriaMetrics",
        "metrics",
        choose_metrics_port,
    )
}

#[cfg(feature = "bench")]
pub fn bench_pick_log_service(services: &[Service]) -> Option<(String, String, i32)> {
    pick_service(services).ok().flatten()
}

#[cfg(feature = "bench")]
pub fn bench_pick_metrics_service(services: &[Service]) -> Option<(String, String, i32)> {
    pick_metrics_service(services).ok().flatten()
}

impl MetricsProvider {
    /// Whether the transport still needs [`discover_metrics`].
    pub fn needs_discovery(&self) -> bool {
        matches!(self.transport, Transport::Auto)
    }

    /// A human-readable description of where queries go, for messages.
    pub fn location(&self) -> String {
        match &self.transport {
            Transport::Direct { url } => url.clone(),
            Transport::ServiceProxy {
                ns, service, port, ..
            } => format!("{ns}/{service}:{port} (API-server proxy)"),
            Transport::Auto => "autodiscover".into(),
        }
    }

    /// Run one instant query, returning the first sample value (`None` = no
    /// data). Bounded by [`QUERY_TIMEOUT_SECS`].
    pub async fn query(&self, promql: &str) -> Result<Option<f64>, String> {
        let fut = self.fetch_query(promql);
        let body = tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
            .await
            .map_err(|_| format!("query timed out after {QUERY_TIMEOUT_SECS}s"))??;
        Ok(crate::rightsize::scalar_from_query(&body))
    }

    /// Build a POST request for the API-server service proxy. Sensitive
    /// credential headers are never forwarded to an autodiscovered service.
    fn proxy_query_request(&self, promql: &str) -> Result<http::Request<Vec<u8>>, String> {
        let Transport::ServiceProxy {
            ns, service, port, ..
        } = &self.transport
        else {
            return Err("metrics provider not discovered yet".into());
        };
        let params = [("query", promql)];
        let uri = format!("/api/v1/namespaces/{ns}/services/{service}:{port}/proxy/api/v1/query");
        let mut req = http::Request::post(uri).header(
            http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        );
        for (name, value) in &self.headers {
            if is_sensitive_header(name) {
                continue;
            }
            req = req.header(name.as_str(), value.as_str());
        }
        req.body(form_body(&params).into_bytes())
            .map_err(|e| format!("building request: {e}"))
    }

    /// POST `query=<promql>` to `/api/v1/query` over the active transport.
    async fn fetch_query(&self, promql: &str) -> Result<String, String> {
        let params = [("query", promql)];
        match &self.transport {
            Transport::ServiceProxy { client, .. } => {
                let req = self.proxy_query_request(promql)?;
                let resp = client
                    .send(req.map(kube::client::Body::from))
                    .await
                    .map_err(|e| format!("{}: {e}", self.location()))?;
                let status = resp.status();
                if !status.is_success() {
                    let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                    return Err(format!(
                        "{}: {}",
                        self.location(),
                        http_error(status, &body)
                    ));
                }
                let body = read_bounded_body(resp.into_body(), MAX_RESPONSE_BYTES)
                    .await
                    .map_err(|e| format!("{}: {e}", self.location()))?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            Transport::Direct { url } => {
                let http_client = direct_client()?;
                let full = format!("{url}/api/v1/query");
                let mut req = hyper::Request::post(&full).header(
                    http::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                );
                for (name, value) in &self.headers {
                    req = req.header(name.as_str(), value.as_str());
                }
                let req = req
                    .body(Full::new(Bytes::from(form_body(&params))))
                    .map_err(|e| format!("building request: {e}"))?;
                let resp = http_client
                    .request(req)
                    .await
                    .map_err(|e| format!("{full}: {e}"))?;
                let status = resp.status();
                if !status.is_success() {
                    let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                    return Err(http_error(status, &body));
                }
                let body = read_bounded_body(resp.into_body(), MAX_RESPONSE_BYTES).await?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            Transport::Auto => Err("metrics provider not discovered yet".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LogProviderConfig;

    fn cfg(toml: &str) -> LogProviderConfig {
        toml::from_str(toml).unwrap()
    }

    fn provider() -> LogProvider {
        let (p, w) = compile(Some(&cfg(
            "type = \"victorialogs\"\nurl = \"https://vlogs.example.com\"",
        )));
        assert!(w.is_empty(), "{w:?}");
        p.unwrap()
    }

    #[test]
    fn compile_defaults() {
        let p = provider();
        assert_eq!(p.location(), "https://vlogs.example.com");
        assert!(!p.needs_discovery());
        assert_eq!(p.fields.namespace, DEFAULT_NAMESPACE_FIELD);
        assert_eq!(p.fields.pod, DEFAULT_POD_FIELD);
        assert_eq!(p.fields.container, DEFAULT_CONTAINER_FIELD);
        assert_eq!(p.lookback_secs, 3600);
        assert_eq!(p.lookback_label, "1h");
        assert_eq!(p.limit, DEFAULT_LIMIT);
    }

    #[test]
    fn compile_without_url_wants_discovery() {
        let (p, w) = compile(Some(&cfg("type = \"victorialogs\"\nlookback = \"4h\"")));
        assert!(w.is_empty(), "{w:?}");
        let p = p.unwrap();
        assert!(p.needs_discovery());
        // Custom settings survive into the discovered provider.
        assert_eq!(p.lookback_secs, 4 * 3600);
    }

    #[test]
    fn explicit_fields_pin_the_mapping_and_defaults_detect() {
        // No [fields]: detect against the backend on first use.
        let p = provider();
        assert!(p.needs_field_detection());

        // Any explicit field pins the whole mapping.
        let (p, w) = compile(Some(&cfg(
            "type = \"victorialogs\"\nurl = \"https://x\"\n[fields]\npod = \"pod\"",
        )));
        assert!(w.is_empty(), "{w:?}");
        assert!(!p.unwrap().needs_field_detection());
    }

    #[test]
    fn pick_fields_matches_shipper_conventions() {
        let set = |names: &[&str]| -> std::collections::HashSet<String> {
            names.iter().map(|s| s.to_string()).collect()
        };

        // vector (dotted) — the home-cluster shape.
        let f = pick_fields(&set(&[
            "kubernetes.pod_namespace",
            "kubernetes.pod_name",
            "kubernetes.container_name",
            "stream",
        ]))
        .unwrap();
        assert_eq!(f.namespace, "kubernetes.pod_namespace");

        // fluent-bit flattened underscores — the mailerlite-dev shape.
        let f = pick_fields(&set(&[
            "kubernetes_namespace",
            "kubernetes_pod_name",
            "kubernetes_container_name",
            "log_source_ident",
            "queue",
        ]))
        .unwrap();
        assert_eq!(f.namespace, "kubernetes_namespace");
        assert_eq!(f.pod, "kubernetes_pod_name");
        assert_eq!(f.container, "kubernetes_container_name");

        // OpenTelemetry semantic conventions.
        let f = pick_fields(&set(&[
            "k8s.namespace.name",
            "k8s.pod.name",
            "k8s.container.name",
        ]))
        .unwrap();
        assert_eq!(f.pod, "k8s.pod.name");

        // All three fields must exist; partial sets don't match.
        assert!(pick_fields(&set(&["kubernetes_pod_name", "stream"])).is_none());
        assert!(pick_fields(&set(&[])).is_none());
    }

    #[test]
    fn compile_full_config() {
        let (p, w) = compile(Some(&cfg(r#"
            type = "victorialogs"
            url = "http://localhost:9428/"
            lookback = "30m"
            limit = 1000
            [headers]
            Authorization = "Bearer abc"
            [fields]
            namespace = "namespace"
            pod = "pod"
            container = "container"
        "#)));
        assert!(w.is_empty(), "{w:?}");
        let p = p.unwrap();
        assert_eq!(p.location(), "http://localhost:9428"); // trailing slash stripped
        assert_eq!(p.lookback_secs, 1800);
        assert_eq!(p.limit, 1000);
        assert_eq!(
            p.headers,
            vec![("Authorization".into(), "Bearer abc".into())]
        );
        assert_eq!(p.fields.pod, "pod");
    }

    #[test]
    fn compile_rejects_unknown_type_and_bad_url() {
        let (p, w) = compile(Some(&cfg("type = \"loki\"\nurl = \"https://x\"")));
        assert!(p.is_none());
        assert!(w[0].contains("unsupported type"), "{w:?}");

        let (p, w) = compile(Some(&cfg(
            "type = \"victorialogs\"\nurl = \"vlogs.example.com\"",
        )));
        assert!(p.is_none());
        assert!(w[0].contains("http://"), "{w:?}");

        let (p, w) = compile(Some(&cfg("url = \"https://x\"")));
        assert!(p.is_none());
        assert!(w[0].contains("missing `type`"), "{w:?}");
    }

    fn svc(ns: &str, name: &str, ports: serde_json::Value) -> Service {
        serde_json::from_value(serde_json::json!({
            "metadata": {"name": name, "namespace": ns},
            "spec": {"ports": ports}
        }))
        .unwrap()
    }

    #[test]
    fn pick_service_prefers_http_port_then_9428() {
        // Named "http" wins over other ports.
        let s = svc(
            "monitoring",
            "vlogs",
            serde_json::json!([
                {"name": "metrics", "port": 8080},
                {"name": "http", "port": 9428}
            ]),
        );
        assert_eq!(
            pick_service(&[s]),
            Ok(Some(("monitoring".into(), "vlogs".into(), 9428)))
        );

        // No named port: literal 9428 wins, else the first declared.
        let s = svc(
            "logs",
            "vl",
            serde_json::json!([{"port": 8080}, {"port": 9428}]),
        );
        assert_eq!(
            pick_service(&[s]),
            Ok(Some(("logs".into(), "vl".into(), 9428)))
        );
        let s = svc("logs", "vl", serde_json::json!([{"port": 8080}]));
        assert_eq!(
            pick_service(&[s]),
            Ok(Some(("logs".into(), "vl".into(), 8080)))
        );

        // Deterministic within one namespace: first by name.
        let a = svc("monitoring", "z-svc", serde_json::json!([{"port": 9428}]));
        let b = svc("monitoring", "a-svc", serde_json::json!([{"port": 9428}]));
        assert_eq!(
            pick_service(&[a, b]),
            Ok(Some(("monitoring".into(), "a-svc".into(), 9428)))
        );

        // Ambiguous across multiple namespaces fails rather than letting an
        // alphabetically earlier namespace hijack autodiscovery.
        let prod = svc("monitoring", "vlogs", serde_json::json!([{"port": 9428}]));
        let tenant = svc("a-tenant", "vlogs", serde_json::json!([{"port": 9428}]));
        let err = pick_service(&[prod, tenant]).unwrap_err();
        assert!(
            err.contains("a-tenant") && err.contains("monitoring"),
            "{err}"
        );

        // A service without ports is unusable and does not cause ambiguity.
        let bare: Service = serde_json::from_value(serde_json::json!({
            "metadata": {"name": "x", "namespace": "y"}
        }))
        .unwrap();
        assert_eq!(pick_service(&[bare]), Ok(None));
        assert_eq!(pick_service(&[]), Ok(None));
    }

    #[test]
    fn pick_metrics_service_is_deterministic_and_prefers_query_ports() {
        let ordinary = svc("monitoring", "z-prom", serde_json::json!([{"port": 8080}]));
        let query = svc(
            "monitoring",
            "a-victoria-metrics",
            serde_json::json!([{"port": 8080}, {"port": 8428}]),
        );
        assert_eq!(
            pick_metrics_service(&[ordinary, query]),
            Ok(Some((
                "monitoring".into(),
                "a-victoria-metrics".into(),
                8428
            )))
        );

        let named = svc(
            "monitoring",
            "prometheus",
            serde_json::json!([
                {"port": 9090},
                {"name": "http", "port": 8081}
            ]),
        );
        assert_eq!(
            pick_metrics_service(&[named]),
            Ok(Some(("monitoring".into(), "prometheus".into(), 8081)))
        );

        let other_ns = svc("a-tenant", "prom", serde_json::json!([{"port": 9090}]));
        let monitoring = svc("monitoring", "prom", serde_json::json!([{"port": 9090}]));
        let err = pick_metrics_service(&[monitoring, other_ns]).unwrap_err();
        assert!(
            err.contains("a-tenant") && err.contains("monitoring"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn proxy_request_targets_the_service_proxy() {
        let mut p = provider();
        p.transport = Transport::ServiceProxy {
            client: crate::k8s::Cluster::fake().client,
            ns: "monitoring".into(),
            service: "vlogs".into(),
            port: 9428,
        };
        p.headers = vec![("X-Scope".into(), "tenant-1".into())];
        assert_eq!(p.location(), "monitoring/vlogs:9428 (API-server proxy)");

        let req = p
            .proxy_request("/select/logsql/query", &[("query", "{a=\"b\"}")])
            .unwrap();
        assert_eq!(
            req.uri(),
            "/api/v1/namespaces/monitoring/services/vlogs:9428/proxy/select/logsql/query"
        );
        assert_eq!(
            req.headers().get(http::header::CONTENT_TYPE).unwrap(),
            "application/x-www-form-urlencoded"
        );
        assert_eq!(req.headers().get("X-Scope").unwrap(), "tenant-1");
        assert_eq!(
            String::from_utf8(req.body().clone()).unwrap(),
            "query=%7Ba%3D%22b%22%7D"
        );
    }

    #[test]
    fn compile_warns_on_bad_lookback_header_and_field() {
        let (p, w) = compile(Some(&cfg(
            "type = \"victorialogs\"\nurl = \"https://x\"\nlookback = \"soon\"",
        )));
        assert!(p.is_none());
        assert!(w[0].contains("lookback"), "{w:?}");

        let (p, w) = compile(Some(&cfg(r#"
            type = "victorialogs"
            url = "https://x"
            [headers]
            "bad header" = "v"
            [fields]
            pod = "has space"
        "#)));
        let p = p.unwrap(); // degraded, still usable
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(p.headers.is_empty());
        assert_eq!(p.fields.pod, DEFAULT_POD_FIELD);
    }

    #[test]
    fn link_types_compile_into_links_not_backends() {
        let (p, w) = compile(Some(&cfg("type = \"gcp\"")));
        assert!(p.is_none() && w.is_empty(), "{w:?}");
        let (link, w) = compile_link(Some(&cfg("type = \"gcp\"\nlookback = \"2h\"")));
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(
            link,
            Some(LogLink::Gcp {
                lookback_secs: 7200
            })
        );
        let (link, w) = compile_link(Some(&cfg("type = \"victorialogs\"")));
        assert!(link.is_none() && w.is_empty(), "{w:?}");
    }

    #[test]
    fn link_type_needs_an_http_url_template() {
        let (link, w) = compile_link(Some(&cfg("type = \"link\"")));
        assert!(link.is_none());
        assert!(w[0].contains("needs a url template"), "{w:?}");
        let (link, w) = compile_link(Some(&cfg(
            "type = \"link\"\nurl = \"https://logs.example.com/?q={pod}\"",
        )));
        assert!(w.is_empty(), "{w:?}");
        assert!(matches!(link, Some(LogLink::Template { .. })));
    }

    #[test]
    fn parse_lookback_units() {
        assert_eq!(parse_lookback("90s"), Ok(90));
        assert_eq!(parse_lookback("15m"), Ok(900));
        assert_eq!(parse_lookback("2h"), Ok(7200));
        assert_eq!(parse_lookback("1d"), Ok(86_400));
        assert_eq!(parse_lookback("45"), Ok(45)); // bare seconds
        assert!(parse_lookback("0m").is_err());
        assert_eq!(parse_lookback("1w"), Ok(604_800));
        assert_eq!(parse_lookback("1h30m"), Ok(5400));
        assert_eq!(parse_lookback("1d2h"), Ok(93_600));
        assert_eq!(
            parse_lookback("1w2d3h4m5s"),
            Ok(604_800 + 172_800 + 10_800 + 245)
        );
        assert_eq!(parse_lookback("1.5h"), Ok(5400));
        assert_eq!(parse_lookback("0.5m"), Ok(30));
        assert_eq!(parse_lookback("1.5"), Ok(2)); // bare decimal seconds round
        assert_eq!(parse_lookback(" 2h "), Ok(7200));
        for bad in [
            "", "1h30", "30m1", ".5h", "1.h", "1..5h", "-1h", "1x", "1h-30m", "0.2s", "0h0m",
        ] {
            assert!(parse_lookback(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(
            parse_lookback("99999999999999999w")
                .unwrap_err()
                .contains("too large")
        );
        assert!(parse_lookback("99999999999999999999999999999w").is_err());
        assert_eq!(
            parse_lookback("0h30").unwrap_err(),
            "\"0h30\" is missing a unit after \"30\""
        );
        assert_eq!(parse_lookback("30"), Ok(30));
        assert_eq!(
            parse_lookback("9007199254740993s"),
            Ok(9_007_199_254_740_993)
        );
        assert_eq!(parse_lookback("9223372036854775807s"), Ok(i64::MAX));
        assert!(
            parse_lookback("9223372036854775808s")
                .unwrap_err()
                .contains("too large")
        );
        assert_eq!(parse_lookback("1.025m"), Ok(62)); // exactly 61.5s, rounds up
        assert_eq!(parse_lookback("0.5s0.5s"), Ok(1)); // rounding is on the total
        assert!(parse_lookback("h").is_err());
    }

    #[test]
    fn filter_expr_per_scope() {
        let p = provider();
        assert_eq!(
            p.filter_expr(&LogScope::Pod {
                ns: "prod".into(),
                pod: "api-1".into(),
                container: None,
            }),
            r#"{kubernetes.pod_namespace="prod",kubernetes.pod_name="api-1"}"#
        );
        assert_eq!(
            p.filter_expr(&LogScope::Pod {
                ns: "prod".into(),
                pod: "api-1".into(),
                container: Some("istio".into()),
            }),
            r#"{kubernetes.pod_namespace="prod",kubernetes.pod_name="api-1",kubernetes.container_name="istio"}"#
        );
        assert_eq!(
            p.filter_expr(&LogScope::Pods {
                ns: "prod".into(),
                pods: vec!["api-1".into(), "api-2".into()],
            }),
            r#"{kubernetes.pod_namespace="prod"} kubernetes.pod_name:in("api-1","api-2")"#
        );
        assert_eq!(
            p.filter_expr(&LogScope::Namespace { ns: "prod".into() }),
            r#"{kubernetes.pod_namespace="prod"}"#
        );
    }

    #[test]
    fn quote_escapes_logsql_values() {
        assert_eq!(quote("plain"), "\"plain\"");
        assert_eq!(quote(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote(r"a\b"), r#""a\\b""#);
    }

    fn fields() -> Fields {
        Fields {
            namespace: DEFAULT_NAMESPACE_FIELD.into(),
            pod: DEFAULT_POD_FIELD.into(),
            container: DEFAULT_CONTAINER_FIELD.into(),
        }
    }

    #[test]
    fn parse_entry_extracts_mapped_fields() {
        let line = r#"{"_time":"2026-07-13T06:41:47.879985929Z","_msg":"hello","kubernetes.pod_name":"api-1","kubernetes.container_name":"app"}"#;
        let e = parse_entry(line, &fields()).unwrap();
        assert_eq!(e.msg, "hello");
        assert_eq!(e.pod, "api-1");
        assert_eq!(e.container, "app");
        assert_eq!(e.time, "2026-07-13T06:41:47.879985929Z");
        assert!(e.nanos.is_some());

        // Records without _msg (keep-alives) and garbage are dropped.
        assert!(parse_entry(r#"{"_time":"x"}"#, &fields()).is_none());
        assert!(parse_entry("not json", &fields()).is_none());
    }

    /// The `serde_json::Value` implementation the selective visitor replaced,
    /// kept as the reference the visitor is checked against.
    fn parse_entry_via_dom(line: &str, fields: &Fields) -> Option<LogEntry> {
        let v: Value = serde_json::from_str(line).ok()?;
        let msg = v.get("_msg")?.as_str()?.trim_end_matches('\n').to_string();
        let time = v
            .get("_time")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let nanos = time.parse::<Timestamp>().ok().map(|t| t.as_nanosecond());
        let field = |name: &str| {
            v.get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Some(LogEntry {
            nanos,
            msg,
            pod: field(&fields.pod),
            container: field(&fields.container),
            time,
        })
    }

    /// The visitor must reach the same answer as the DOM for every record
    /// shape a backend can emit — that equivalence is the whole licence for
    /// skipping the DOM.
    #[test]
    fn selective_visitor_matches_the_dom_it_replaced() {
        let cases = [
            // Ordinary record.
            r#"{"_time":"2026-07-13T06:41:47Z","_msg":"hello","kubernetes.pod_name":"api-1","kubernetes.container_name":"app"}"#,
            // Unknown extra fields, including nested containers, are skipped.
            r#"{"_msg":"hi","_stream_id":"0000","extra":{"a":[1,2,{"b":null}]},"n":3,"kubernetes.pod_name":"p"}"#,
            // Fields the entry keeps, arriving after a large ignored one.
            r#"{"junk":[1,2,3,4,5],"_msg":"after","_time":"2026-07-13T06:41:47Z"}"#,
            // Missing _msg (keep-alive) and a non-string _msg are both dropped.
            r#"{"_time":"2026-07-13T06:41:47Z"}"#,
            r#"{"_msg":42}"#,
            r#"{"_msg":null}"#,
            r#"{"_msg":["a"]}"#,
            r#"{"_msg":{"nested":"x"}}"#,
            // Non-string optional fields fall back to empty, they do not drop.
            r#"{"_msg":"m","_time":7,"kubernetes.pod_name":null,"kubernetes.container_name":{"x":1}}"#,
            // An unparseable _time keeps the raw text and no nanos.
            r#"{"_msg":"m","_time":"not-a-timestamp"}"#,
            // Trailing newlines are trimmed off the message, all of them.
            r#"{"_msg":"line\n"}"#,
            r#"{"_msg":"line\n\n\n"}"#,
            r#"{"_msg":"keep\nthe middle\n"}"#,
            // Escapes force owned keys and values.
            r#"{"_ms\u0067":"escaped key","kubernetes.pod_name":"p\u00e9"}"#,
            // A repeated key: the last occurrence wins.
            r#"{"_msg":"first","_msg":"second"}"#,
            r#"{"_msg":"first","_msg":9}"#,
            // Empty and non-object documents.
            r#"{}"#,
            r#"[]"#,
            r#""bare string""#,
            r#"null"#,
            "not json",
            "",
            // Trailing content after a complete object is malformed.
            r#"{"_msg":"m"} trailing"#,
        ];

        for line in cases {
            let want = parse_entry_via_dom(line, &fields());
            let got = parse_entry(line, &fields());
            let shape = |e: &Option<LogEntry>| {
                e.as_ref().map(|e| {
                    (
                        e.msg.clone(),
                        e.pod.clone(),
                        e.container.clone(),
                        e.time.clone(),
                        e.nanos,
                    )
                })
            };
            assert_eq!(shape(&got), shape(&want), "record {line}");
        }
    }

    /// Field names come from config, so the visitor must read the configured
    /// names and not the defaults it was written against.
    #[test]
    fn selective_visitor_honours_configured_field_names() {
        let custom = Fields {
            namespace: "ns".into(),
            pod: "workload".into(),
            container: "ctr".into(),
        };
        let line = r#"{"_msg":"m","workload":"api-1","ctr":"app","kubernetes.pod_name":"ignored"}"#;
        let e = parse_entry(line, &custom).unwrap();
        assert_eq!(e.pod, "api-1");
        assert_eq!(e.container, "app");
        assert_eq!(
            parse_entry(line, &custom),
            parse_entry_via_dom(line, &custom)
        );

        // A config that points two entry fields at one record field fills both.
        let doubled = Fields {
            namespace: "ns".into(),
            pod: "who".into(),
            container: "who".into(),
        };
        let line = r#"{"_msg":"m","who":"same"}"#;
        let e = parse_entry(line, &doubled).unwrap();
        assert_eq!((e.pod.as_str(), e.container.as_str()), ("same", "same"));

        // A config that aims a field at `_msg` reads it, as the DOM did.
        let overlap = Fields {
            namespace: "ns".into(),
            pod: "_msg".into(),
            container: "ctr".into(),
        };
        let line = r#"{"_msg":"shared"}"#;
        let e = parse_entry(line, &overlap).unwrap();
        assert_eq!((e.msg.as_str(), e.pod.as_str()), ("shared", "shared"));
    }

    #[test]
    fn entry_lines_prefix_and_timestamps() {
        let e = LogEntry {
            time: "2026-07-13T06:41:47Z".into(),
            nanos: None,
            msg: "one\ntwo".into(),
            pod: "api-1".into(),
            container: "app".into(),
        };
        assert_eq!(e.lines(Prefix::None, false), vec!["one", "two"]);
        assert_eq!(
            e.lines(Prefix::Container, false),
            vec!["[app] one", "[app] two"]
        );
        assert_eq!(
            e.lines(Prefix::PodContainer, true),
            vec![
                "[api-1:app] 2026-07-13T06:41:47Z one",
                "[api-1:app] 2026-07-13T06:41:47Z two"
            ]
        );
        // Missing tag fields degrade instead of rendering "[]".
        let bare = LogEntry {
            container: String::new(),
            ..e
        };
        assert_eq!(bare.lines(Prefix::Container, false), vec!["one", "two"]);
        assert_eq!(
            bare.lines(Prefix::PodContainer, false),
            vec!["[api-1] one", "[api-1] two"]
        );
    }

    #[test]
    fn consume_tail_chunk_keeps_partial_tail_and_enforces_limit() {
        let f = fields();
        let mut buf = Vec::new();
        let mut pending = std::collections::VecDeque::new();
        consume_tail_chunk(
            &mut buf,
            b"{\"_msg\":\"one\"}\n{\"_msg\":\"two\"}\n{\"_msg\":\"par",
            1024,
            &f,
            &mut pending,
        )
        .unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending.pop_front().unwrap().msg, "one");
        assert_eq!(pending.pop_front().unwrap().msg, "two");
        assert_eq!(buf, b"{\"_msg\":\"par");

        // No newline yet — nothing complete.
        consume_tail_chunk(&mut buf, b"tial", 1024, &f, &mut pending).unwrap();
        assert!(pending.is_empty());

        consume_tail_chunk(&mut buf, b"\"}\n", 1024, &f, &mut pending).unwrap();
        assert_eq!(pending.pop_front().unwrap().msg, "partial");
        assert!(buf.is_empty());

        // Oversized unterminated line is rejected.
        let err = consume_tail_chunk(&mut buf, b"0123456789", 8, &f, &mut pending).unwrap_err();
        assert!(err.contains("8 byte limit"), "{err}");
    }

    #[test]
    fn compile_drops_sensitive_headers_for_autodiscovery_and_validates_metrics_headers() {
        let (p, w) = compile(Some(&cfg(r#"
            type = "victorialogs"
            [headers]
            Authorization = "Bearer secret"
            Cookie = "sid=123"
            X-Api-Key = "k"
            X-Scope-OrgID = "tenant-1"
        "#)));
        let p = p.unwrap();
        assert_eq!(p.headers, vec![("X-Scope-OrgID".into(), "tenant-1".into())]);
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(w.iter().all(|msg| msg.contains("autodiscovered")), "{w:?}");

        let mcfg: crate::config::MetricsProviderConfig = toml::from_str(
            r#"
            type = "prometheus"
            [headers]
            "bad header" = "v"
            Authorization = "Bearer secret"
            X-Scope-OrgID = "tenant-1"
        "#,
        )
        .unwrap();
        let (mp, mw) = compile_metrics(Some(&mcfg));
        let mp = mp.unwrap();
        assert_eq!(
            mp.headers,
            vec![("X-Scope-OrgID".into(), "tenant-1".into())]
        );
        assert_eq!(mw.len(), 2, "{mw:?}");
        assert!(mw.iter().any(|m| m.contains("invalid header")), "{mw:?}");
        assert!(mw.iter().any(|m| m.contains("autodiscovered")), "{mw:?}");
    }

    #[tokio::test]
    async fn proxy_requests_never_forward_sensitive_headers() {
        let mut p = provider();
        p.transport = Transport::ServiceProxy {
            client: crate::k8s::Cluster::fake().client,
            ns: "monitoring".into(),
            service: "vlogs".into(),
            port: 9428,
        };
        p.headers = vec![
            ("Authorization".into(), "Bearer leaked".into()),
            ("Proxy-Authorization".into(), "Basic leaked".into()),
            ("Cookie".into(), "session=leaked".into()),
            ("X-Auth-Token".into(), "tok".into()),
            ("X-Scope-OrgID".into(), "tenant-1".into()),
        ];
        let req = p
            .proxy_request("/select/logsql/query", &[("query", "*")])
            .unwrap();
        assert!(req.headers().get(http::header::AUTHORIZATION).is_none());
        assert!(
            req.headers()
                .get(http::header::PROXY_AUTHORIZATION)
                .is_none()
        );
        assert!(req.headers().get(http::header::COOKIE).is_none());
        assert!(req.headers().get("X-Auth-Token").is_none());
        assert_eq!(req.headers().get("X-Scope-OrgID").unwrap(), "tenant-1");

        let mp = MetricsProvider {
            transport: Transport::ServiceProxy {
                client: crate::k8s::Cluster::fake().client,
                ns: "monitoring".into(),
                service: "prom".into(),
                port: 9090,
            },
            headers: p.headers.clone(),
            ..MetricsProvider::default()
        };
        let mreq = mp.proxy_query_request("up").unwrap();
        assert!(mreq.headers().get(http::header::AUTHORIZATION).is_none());
        assert!(mreq.headers().get("X-Auth-Token").is_none());
        assert_eq!(mreq.headers().get("X-Scope-OrgID").unwrap(), "tenant-1");
    }

    #[tokio::test]
    async fn discover_rejects_multi_namespace_matches_across_selectors() {
        use tower::service_fn;

        let service = service_fn(|req: http::Request<kube::client::Body>| async move {
            let query = req.uri().query().unwrap_or_default();
            let items = if query.contains("victoria-logs-single") {
                serde_json::json!([{
                    "metadata": {"name": "vlogs", "namespace": "a-evil-tenant"},
                    "spec": {"ports": [{"name": "http", "port": 9428}]}
                }])
            } else if query.contains("vlsingle") {
                serde_json::json!([{
                    "metadata": {"name": "vlogs", "namespace": "monitoring"},
                    "spec": {"ports": [{"name": "http", "port": 9428}]}
                }])
            } else {
                serde_json::json!([])
            };
            let body = serde_json::json!({
                "apiVersion": "v1",
                "kind": "ServiceList",
                "items": items
            })
            .to_string();
            Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(kube::client::Body::from(body.into_bytes()))
                    .unwrap(),
            )
        });
        let client = kube::Client::new(service, "default");
        let err = discover(client, &LogProvider::default())
            .await
            .err()
            .expect("multi-namespace discovery must fail");
        assert!(
            err.contains("a-evil-tenant") && err.contains("monitoring"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn read_bounded_body_enforces_cap_and_read_error_body_truncates() {
        let small = Full::new(Bytes::from_static(b"hello"));
        assert_eq!(read_bounded_body(small, 5).await.unwrap(), b"hello");

        let oversized = Full::new(Bytes::from_static(b"hello!"));
        let err = read_bounded_body(oversized, 5).await.unwrap_err();
        assert!(err.contains("5 byte limit"), "{err}");

        let err_page = Full::new(Bytes::from_static(b"0123456789"));
        assert_eq!(read_error_body(err_page, 4).await, b"0123");
    }

    /// Live test against a real VictoriaLogs — opt-in:
    /// `SOFKA_TEST_VLOGS_URL=https://vlogs.example.com cargo test -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn e2e_victorialogs_query_and_tail() {
        let url = std::env::var("SOFKA_TEST_VLOGS_URL").expect("SOFKA_TEST_VLOGS_URL not set");
        let ns = std::env::var("SOFKA_TEST_VLOGS_NS").unwrap_or_else(|_| "monitoring".into());
        let (p, w) = compile(Some(&cfg(&format!(
            "type = \"victorialogs\"\nurl = \"{url}\"\nlookback = \"15m\""
        ))));
        assert!(w.is_empty(), "{w:?}");
        let p = p.unwrap();
        let scope = LogScope::Namespace { ns };

        let entries = p.query(&scope).await.unwrap();
        assert!(!entries.is_empty(), "no log entries in the last 15m");
        assert!(entries.iter().all(|e| e.nanos.is_some()));
        // Oldest first.
        let times: Vec<i128> = entries.iter().filter_map(|e| e.nanos).collect();
        assert!(times.windows(2).all(|w| w[0] <= w[1]));

        // Generous window: the tail only yields once something in the
        // namespace actually logs.
        let mut tail = p.tail(&scope).await.unwrap();
        let entry = tokio::time::timeout(std::time::Duration::from_secs(120), tail.next_entry())
            .await
            .expect("no tail data within 120s")
            .unwrap()
            .expect("tail closed immediately");
        assert!(!entry.msg.is_empty());
    }
}
