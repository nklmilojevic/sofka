use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use k8s_openapi::api::core::v1::{Service, ServicePort};
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, ListParams};
use serde_json::Value;

use crate::config::LogProviderConfig;
use crate::legacy_tls::KubeBearerAuth;

mod link;
pub use link::{LinkTarget, LogLink, selector as link_selector};

const DEFAULT_NAMESPACE_FIELD: &str = "kubernetes.pod_namespace";
const DEFAULT_POD_FIELD: &str = "kubernetes.pod_name";
const DEFAULT_CONTAINER_FIELD: &str = "kubernetes.container_name";
const DEFAULT_LOKI_NAMESPACE_FIELD: &str = "namespace";
const DEFAULT_LOKI_POD_FIELD: &str = "pod";
const DEFAULT_LOKI_CONTAINER_FIELD: &str = "container";
pub const DEFAULT_LOOKBACK: &str = "1h";
const DEFAULT_LIMIT: usize = 300;
#[cfg(not(test))]
const AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(35);
#[cfg(test)]
const AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
const QUERY_TIMEOUT_SECS: u64 = 30;
const CONNECT_TIMEOUT_SECS: u64 = 10;
const WRITE_TIMEOUT_SECS: u64 = 15;
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
const MAX_TAIL_LINE_BYTES: usize = 1024 * 1024;
const LOKI_POLL_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const LOKI_POLL_MAX_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const LOKI_POLL_CATCHUP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);
const LOKI_TAIL_OVERLAP_NS: i128 = 5_000_000_000;
const LOKI_TAIL_IDLE_LOOKBACK_NS: i128 = 30_000_000_000;
const LOKI_MAX_SEEN_ENTRIES: usize = 8_192;
const LOKI_MAX_CONSECUTIVE_ERRORS: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogBackend {
    Auto,
    VictoriaLogs,
    Loki,
}

#[derive(Clone)]
pub struct LogProvider {
    backend: LogBackend,
    transport: Transport,
    headers: Vec<(String, String)>,
    fields: Fields,
    fields_configured: bool,
    lookback_secs: i64,
    pub lookback_label: String,
    limit: usize,
}

impl Default for LogProvider {
    fn default() -> Self {
        Self {
            backend: LogBackend::Auto,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DirectAuth {
    #[default]
    None,
    Kubeconfig,
}

#[derive(Clone)]
enum Transport {
    Direct {
        url: String,
        auth: DirectAuth,
    },
    ServiceProxy {
        client: kube::Client,
        ns: String,
        service: String,
        port: i32,
    },
    Auto,
}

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

impl Fields {
    fn default_for(backend: LogBackend) -> Self {
        match backend {
            LogBackend::Loki => Self {
                namespace: DEFAULT_LOKI_NAMESPACE_FIELD.into(),
                pod: DEFAULT_LOKI_POD_FIELD.into(),
                container: DEFAULT_LOKI_CONTAINER_FIELD.into(),
            },
            LogBackend::VictoriaLogs | LogBackend::Auto => Self::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LogRequest {
    Pod {
        ns: String,
        pod: String,
        container: Option<String>,
        multi_container: bool,
    },
    Selector {
        ns: String,
        labels: String,
    },
    Namespace {
        ns: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum LogScope {
    Pod {
        ns: String,
        pod: String,
        container: Option<String>,
    },
    Pods {
        ns: String,
        pods: Vec<String>,
    },
    Namespace {
        ns: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Prefix {
    None,
    Container,
    PodContainer,
}

#[derive(Debug, PartialEq)]
pub struct LogEntry {
    pub time: String,
    pub nanos: Option<i128>,
    pub msg: String,
    pub pod: String,
    pub container: String,
}

impl LogEntry {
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

pub fn compile(cfg: Option<&LogProviderConfig>) -> (Option<LogProvider>, Vec<String>) {
    let Some(cfg) = cfg else {
        return (None, Vec::new());
    };
    let mut warnings = Vec::new();

    let backend = match cfg.kind.as_str() {
        "victorialogs" => LogBackend::VictoriaLogs,
        "loki" => LogBackend::Loki,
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
    };

    let url = match parse_direct_url("providers.logs", &cfg.url) {
        Ok(url) => url,
        Err(warning) => {
            warnings.push(warning);
            return (None, warnings);
        }
    };
    let Some(auth) = compile_auth(
        "providers.logs",
        cfg.auth.as_deref(),
        url.as_deref().unwrap_or(""),
        &cfg.headers,
        &mut warnings,
    ) else {
        return (None, warnings);
    };
    let transport = match url {
        None => Transport::Auto,
        Some(url) => Transport::Direct { url, auth },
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

    let default_fields = Fields::default_for(backend);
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
        namespace: field(
            "namespace",
            &cfg.fields.namespace,
            &default_fields.namespace,
        ),
        pod: field("pod", &cfg.fields.pod, &default_fields.pod),
        container: field(
            "container",
            &cfg.fields.container,
            &default_fields.container,
        ),
    };

    let fields_configured = cfg.fields.namespace.is_some()
        || cfg.fields.pod.is_some()
        || cfg.fields.container.is_some();

    let provider = LogProvider {
        backend,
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

const LOG_TYPES: &str = "\"victorialogs\", \"loki\", \"gcp\", or \"link\"";

pub fn compile_link(cfg: Option<&LogProviderConfig>) -> (Option<LogLink>, Vec<String>) {
    let Some(cfg) = cfg.filter(|cfg| matches!(cfg.kind.as_str(), "gcp" | "link")) else {
        return (None, Vec::new());
    };
    if let Some(auth) = cfg.auth.as_deref().map(str::trim)
        && auth != "none"
    {
        return (
            None,
            vec![format!(
                "providers.logs: auth = {auth:?} is only supported for \"victorialogs\" and \"loki\" with an explicit https:// url"
            )],
        );
    }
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

const LOKI_FIELD_CONVENTIONS: &[(&str, &str, &str)] = &[
    // promtail / grafana alloy / loki-stack / vector-to-loki bare labels
    (
        DEFAULT_LOKI_NAMESPACE_FIELD,
        DEFAULT_LOKI_POD_FIELD,
        DEFAULT_LOKI_CONTAINER_FIELD,
    ),
    // fluent-bit / fluentd kubernetes filter, flattened
    (
        "kubernetes_namespace",
        "kubernetes_pod_name",
        "kubernetes_container_name",
    ),
    (
        "kubernetes_namespace_name",
        "kubernetes_pod_name",
        "kubernetes_container_name",
    ),
    // OpenTelemetry collector sanitized Prometheus/Loki label names
    ("k8s_namespace_name", "k8s_pod_name", "k8s_container_name"),
    // vector kubernetes fields flattened with underscores
    (
        "kubernetes_pod_namespace",
        "kubernetes_pod_name",
        "kubernetes_container_name",
    ),
    // Loki 3+ UTF-8 dotted labels (OTel / vector / fluentd)
    ("k8s.namespace.name", "k8s.pod.name", "k8s.container.name"),
    (
        DEFAULT_NAMESPACE_FIELD,
        DEFAULT_POD_FIELD,
        DEFAULT_CONTAINER_FIELD,
    ),
    (
        "kubernetes.namespace_name",
        "kubernetes.pod_name",
        "kubernetes.container_name",
    ),
];

fn pick_fields_from(
    names: &std::collections::HashSet<String>,
    conventions: &[(&str, &str, &str)],
) -> Option<Fields> {
    conventions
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

fn pick_fields(names: &std::collections::HashSet<String>) -> Option<Fields> {
    pick_fields_from(names, FIELD_CONVENTIONS)
}

fn pick_loki_fields(names: &std::collections::HashSet<String>) -> Option<Fields> {
    pick_fields_from(names, LOKI_FIELD_CONVENTIONS)
}

// Label selectors that identify a VictoriaLogs query endpoint across the
// common install methods: the `victoria-logs-single` Helm chart, the cluster
// chart (only its `vlselect` component serves queries), and the
// VictoriaMetrics operator's log CRDs.
const DISCOVERY_SELECTORS: &[&str] = &[
    "app.kubernetes.io/name=victoria-logs-single",
    "app.kubernetes.io/name=victoria-logs-cluster,app.kubernetes.io/component=vlselect",
    "app.kubernetes.io/name=vlsingle",
    "app.kubernetes.io/name=vlselect",
    "app.kubernetes.io/name=vlogs",
];

// Label selectors that identify a Grafana Loki query/gateway endpoint across
// common install methods: the `grafana/loki` Helm chart (gateway, distributed
// query-frontend/querier, simple-scalable read, and single-binary) and older
// `loki-stack` installs.
const LOKI_DISCOVERY_SELECTORS: &[&str] = &[
    "app.kubernetes.io/name=loki,app.kubernetes.io/component=gateway",
    "app.kubernetes.io/name=loki,app.kubernetes.io/component=query-frontend",
    "app.kubernetes.io/name=loki,app.kubernetes.io/component=read",
    "app.kubernetes.io/name=loki,app.kubernetes.io/component=querier",
    "app.kubernetes.io/name=loki,app.kubernetes.io/component=single-binary",
    "app.kubernetes.io/name=loki",
    "app=loki",
];

fn compile_auth(
    section: &str,
    raw_auth: Option<&str>,
    url: &str,
    headers: &std::collections::HashMap<String, String>,
    warnings: &mut Vec<String>,
) -> Option<DirectAuth> {
    match raw_auth.map(str::trim) {
        None | Some("none") => Some(DirectAuth::None),
        Some("kubeconfig") => {
            if url.is_empty() {
                warnings.push(format!(
                    "{section}: auth = \"kubeconfig\" requires an explicit https:// url (omit auth for in-cluster autodiscovery)"
                ));
                return None;
            }
            if !url.starts_with("https://") {
                warnings.push(format!(
                    "{section}: auth = \"kubeconfig\" requires an https:// url"
                ));
                return None;
            }
            if headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("authorization"))
            {
                warnings.push(format!(
                    "{section}: auth = \"kubeconfig\" cannot be combined with a static Authorization header"
                ));
                return None;
            }
            Some(DirectAuth::Kubeconfig)
        }
        Some(other) => {
            warnings.push(format!(
                "{section}: unsupported auth {other:?} (expected \"none\" or \"kubeconfig\")"
            ));
            None
        }
    }
}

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

pub async fn discover(client: kube::Client, base: &LogProvider) -> Result<LogProvider, String> {
    let fut = async {
        let (backend, (ns, service, port)) = match base.backend {
            LogBackend::VictoriaLogs => {
                let target = discover_service_opt(
                    &client,
                    DISCOVERY_SELECTORS,
                    "VictoriaLogs",
                    "logs",
                    choose_log_port,
                    |_| true,
                )
                .await?
                .ok_or_else(|| {
                    "no VictoriaLogs service found in the cluster — set [providers.logs] url in config.toml"
                        .to_string()
                })?;
                (LogBackend::VictoriaLogs, target)
            }
            LogBackend::Loki => {
                let target = discover_service_opt(
                    &client,
                    LOKI_DISCOVERY_SELECTORS,
                    "Loki",
                    "logs",
                    choose_loki_port,
                    is_usable_loki_service,
                )
                .await?
                .ok_or_else(|| {
                    "no Loki service found in the cluster — set [providers.logs] url in config.toml"
                        .to_string()
                })?;
                (LogBackend::Loki, target)
            }
            LogBackend::Auto => {
                if let Some(target) = discover_service_opt(
                    &client,
                    DISCOVERY_SELECTORS,
                    "VictoriaLogs",
                    "logs",
                    choose_log_port,
                    |_| true,
                )
                .await?
                {
                    (LogBackend::VictoriaLogs, target)
                } else if let Some(target) = discover_service_opt(
                    &client,
                    LOKI_DISCOVERY_SELECTORS,
                    "Loki",
                    "logs",
                    choose_loki_port,
                    is_usable_loki_service,
                )
                .await?
                {
                    (LogBackend::Loki, target)
                } else {
                    return Err(
                        "no VictoriaLogs or Loki service found in the cluster — set [providers.logs] url in config.toml"
                            .to_string(),
                    );
                }
            }
        };
        let mut provider = base.clone();
        provider.backend = backend;
        if !provider.fields_configured {
            provider.fields = Fields::default_for(backend);
        }
        provider.headers.retain(|(k, _)| !is_sensitive_header(k));
        provider.transport = Transport::ServiceProxy {
            client: client.clone(),
            ns,
            service,
            port,
        };
        Ok(provider)
    };
    let timeout_kind = match base.backend {
        LogBackend::VictoriaLogs => "VictoriaLogs",
        LogBackend::Loki => "Loki",
        LogBackend::Auto => "VictoriaLogs/Loki",
    };
    tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
        .await
        .map_err(|_| {
            format!("discovering {timeout_kind} services timed out after {QUERY_TIMEOUT_SECS}s")
        })?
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
    let fut = discover_service_opt(client, selectors, kind, section, choose_port, |_| true);
    let chosen = tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
        .await
        .map_err(|_| {
            format!("discovering {kind} services timed out after {QUERY_TIMEOUT_SECS}s")
        })??;
    chosen.ok_or_else(|| not_found_msg.to_string())
}

async fn discover_service_opt<F, S>(
    client: &kube::Client,
    selectors: &[&str],
    kind: &str,
    section: &str,
    choose_port: F,
    allow_service: S,
) -> Result<Option<(String, String, i32)>, String>
where
    F: Fn(&[ServicePort]) -> Option<i32>,
    S: Fn(&Service) -> bool,
{
    let api: Api<Service> = Api::all(client.clone());
    let mut namespaces = std::collections::BTreeSet::new();
    let mut chosen: Option<(String, String, i32)> = None;
    for selector in selectors {
        let list = api
            .list(&ListParams::default().labels(selector))
            .await
            .map_err(|e| format!("discovering {kind} services: {e}"))?
            .items;
        let selector_best =
            scan_usable_services(&list, &choose_port, &allow_service, &mut namespaces);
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
    Ok(chosen)
}

fn scan_usable_services<F, S>(
    services: &[Service],
    choose_port: &F,
    allow_service: &S,
    namespaces: &mut std::collections::BTreeSet<String>,
) -> Option<(String, String, i32)>
where
    F: Fn(&[ServicePort]) -> Option<i32>,
    S: Fn(&Service) -> bool,
{
    let mut best: Option<(&str, &str, i32)> = None;
    for s in services {
        if !allow_service(s) {
            continue;
        }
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

// Filter out Loki helper/headless/non-query Services (such as memberlist,
// write, ingester, or cache Services) so broad `app.kubernetes.io/name=loki`
// and `app=loki` selectors pick a query-capable HTTP endpoint.
fn is_usable_loki_service(s: &Service) -> bool {
    if s.spec.as_ref().and_then(|spec| spec.cluster_ip.as_deref()) == Some("None") {
        return false;
    }
    if let Some(component) = s
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get("app.kubernetes.io/component"))
        .map(String::as_str)
    {
        return matches!(
            component,
            "gateway" | "query-frontend" | "read" | "querier" | "single-binary" | "all" | "loki"
        );
    }
    let name = s.metadata.name.as_deref().unwrap_or_default();
    ![
        "-headless",
        "-memberlist",
        "-canary",
        "-write",
        "-ingester",
        "-distributor",
        "-compactor",
        "-ruler",
        "-backend",
        "-cache",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
}

// Prefer Loki's HTTP API port (`http` / `http-metrics`, or port 3100 / 80 /
// 8080) and ignore gRPC (9095) and memberlist (7946) ports.
fn choose_loki_port(ports: &[ServicePort]) -> Option<i32> {
    ports
        .iter()
        .find(|p| matches!(p.name.as_deref(), Some("http" | "http-metrics")))
        .or_else(|| ports.iter().find(|p| p.port == 3100))
        .or_else(|| ports.iter().find(|p| matches!(p.port, 80 | 8080)))
        .or_else(|| {
            ports.iter().find(|p| {
                let name = p.name.as_deref().unwrap_or_default();
                !name.contains("grpc")
                    && !name.contains("memberlist")
                    && !matches!(p.port, 9095 | 7946)
            })
        })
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
fn pick_service_by_port<F, S>(
    services: &[Service],
    kind: &str,
    section: &str,
    choose_port: F,
    allow_service: S,
) -> Result<Option<(String, String, i32)>, String>
where
    F: Fn(&[ServicePort]) -> Option<i32>,
    S: Fn(&Service) -> bool,
{
    let mut namespaces = std::collections::BTreeSet::new();
    let chosen = scan_usable_services(services, &choose_port, &allow_service, &mut namespaces);
    if namespaces.len() > 1 {
        let list: Vec<String> = namespaces.into_iter().collect();
        return Err(format!(
            "multiple {kind} services found across namespaces ({}) — set [providers.{section}] url in config.toml",
            list.join(", ")
        ));
    }
    Ok(chosen)
}

#[cfg(any(test, feature = "bench"))]
fn pick_service(services: &[Service]) -> Result<Option<(String, String, i32)>, String> {
    pick_service_by_port(services, "VictoriaLogs", "logs", choose_log_port, |_| true)
}

#[cfg(test)]
fn pick_loki_service(services: &[Service]) -> Result<Option<(String, String, i32)>, String> {
    pick_service_by_port(
        services,
        "Loki",
        "logs",
        choose_loki_port,
        is_usable_loki_service,
    )
}

pub(crate) fn parse_lookback(s: &str) -> Result<i64, String> {
    const SCALE: i128 = 1_000_000_000_000_000_000;
    let s = s.trim();
    let bad = || format!("{s:?} is not a duration like \"30m\", \"1h30m\" or \"1.5h\"");
    let too_large = || format!("{s:?} is too large");
    let digits_end = |t: &str| t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let mut rest = s;
    let (mut whole, mut frac) = (0i128, 0i128);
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

fn valid_field_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn quote_logql(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// Format a LogQL label identifier: classic Prometheus/Loki identifiers stay
// unquoted; dotted/hyphenated UTF-8 label names (Loki 3+) are quoted.
fn format_loki_label(name: &str) -> String {
    let mut bytes = name.bytes();
    let is_classic = bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if is_classic {
        name.to_string()
    } else {
        quote_logql(name)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DetectFieldsError {
    Auth(String),
    Other(String),
}

enum FetchError {
    Http {
        status: http::StatusCode,
        message: String,
    },
    Auth(String),
    Other(String),
}

impl From<FetchError> for DetectFieldsError {
    fn from(err: FetchError) -> Self {
        match err {
            FetchError::Auth(message) => Self::Auth(message),
            FetchError::Http { message, .. } | FetchError::Other(message) => Self::Other(message),
        }
    }
}

impl FetchError {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Http { status, .. } => {
                status.is_server_error()
                    || *status == http::StatusCode::TOO_MANY_REQUESTS
                    || *status == http::StatusCode::REQUEST_TIMEOUT
            }
            Self::Auth(_) => false,
            Self::Other(_) => true,
        }
    }

    fn into_message(self) -> String {
        match self {
            Self::Http { message, .. } | Self::Auth(message) | Self::Other(message) => message,
        }
    }
}

impl LogProvider {
    pub fn kind_label(&self) -> &'static str {
        match self.backend {
            LogBackend::Loki => "loki",
            LogBackend::VictoriaLogs | LogBackend::Auto => "victorialogs",
        }
    }

    // The LogsQL filter expression selecting `scope`, without pipes. Stream
    // filters (`{...}`) keep the query on the narrow set of per-pod streams
    // instead of scanning the whole time range.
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

    fn loki_filter_expr(&self, scope: &LogScope) -> String {
        let f = &self.fields;
        let ns_label = format_loki_label(&f.namespace);
        let pod_label = format_loki_label(&f.pod);
        let ctr_label = format_loki_label(&f.container);
        match scope {
            LogScope::Pod {
                ns,
                pod,
                container: None,
            } => format!(
                "{{{}={},{}={}}}",
                ns_label,
                quote_logql(ns),
                pod_label,
                quote_logql(pod)
            ),
            LogScope::Pod {
                ns,
                pod,
                container: Some(c),
            } => format!(
                "{{{}={},{}={},{}={}}}",
                ns_label,
                quote_logql(ns),
                pod_label,
                quote_logql(pod),
                ctr_label,
                quote_logql(c)
            ),
            LogScope::Pods { ns, pods } => {
                if let [only] = pods.as_slice() {
                    format!(
                        "{{{}={},{}={}}}",
                        ns_label,
                        quote_logql(ns),
                        pod_label,
                        quote_logql(only)
                    )
                } else {
                    let pattern = pods
                        .iter()
                        .map(|p| regex::escape(p))
                        .collect::<Vec<_>>()
                        .join("|");
                    format!(
                        "{{{}={},{}=~{}}}",
                        ns_label,
                        quote_logql(ns),
                        pod_label,
                        quote_logql(&pattern)
                    )
                }
            }
            LogScope::Namespace { ns } => format!("{{{}={}}}", ns_label, quote_logql(ns)),
        }
    }

    pub fn needs_discovery(&self) -> bool {
        matches!(self.transport, Transport::Auto)
    }

    pub fn set_lookback(&mut self, secs: i64, label: String) {
        self.lookback_secs = secs;
        self.lookback_label = label;
    }

    pub fn needs_field_detection(&self) -> bool {
        !self.fields_configured
    }

    pub fn field_names(&self) -> String {
        format!(
            "{}/{}/{}",
            self.fields.namespace, self.fields.pod, self.fields.container
        )
    }

    async fn resolve_transport_auth(
        &self,
        bearer_auth: &KubeBearerAuth,
    ) -> Result<Option<http::HeaderValue>, FetchError> {
        let Transport::Direct { url, auth } = &self.transport else {
            return Ok(None);
        };
        resolve_direct_auth_header_with_timeout(url, *auth, bearer_auth).await
    }

    pub(crate) async fn detect_fields(
        &self,
        bearer_auth: &KubeBearerAuth,
    ) -> Result<Option<LogProvider>, DetectFieldsError> {
        let auth_header = self
            .resolve_transport_auth(bearer_auth)
            .await
            .map_err(DetectFieldsError::from)?;
        let now = Timestamp::now();
        let start = Timestamp::from_second(now.as_second() - self.lookback_secs)
            .unwrap_or(Timestamp::UNIX_EPOCH);
        match self.backend {
            LogBackend::Loki => {
                let start_ns = start.as_nanosecond().to_string();
                let end_ns = now.as_nanosecond().max(start.as_nanosecond()).to_string();
                let params = [("start", start_ns.as_str()), ("end", end_ns.as_str())];
                let fut =
                    self.fetch_get_text_with_auth("/loki/api/v1/labels", &params, auth_header);
                let text =
                    tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
                        .await
                        .map_err(|_| {
                            DetectFieldsError::Other(format!(
                                "field detection timed out after {QUERY_TIMEOUT_SECS}s"
                            ))
                        })?
                        .map_err(DetectFieldsError::from)?;

                let names = parse_loki_labels_response(&text).map_err(DetectFieldsError::Other)?;
                Ok(pick_loki_fields(&names).map(|fields| {
                    let mut p = self.clone();
                    p.fields = fields;
                    p.fields_configured = true;
                    p
                }))
            }
            LogBackend::VictoriaLogs | LogBackend::Auto => {
                let params = [("query", "*"), ("start", &start.to_string())];
                let fut = self.fetch_text_with_auth(
                    "/select/logsql/stream_field_names",
                    &params,
                    auth_header,
                );
                let text =
                    tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
                        .await
                        .map_err(|_| {
                            DetectFieldsError::Other(format!(
                                "field detection timed out after {QUERY_TIMEOUT_SECS}s"
                            ))
                        })?
                        .map_err(DetectFieldsError::from)?;

                let names: std::collections::HashSet<String> = serde_json::from_str::<Value>(&text)
                    .map_err(|e| {
                        DetectFieldsError::Other(format!(
                            "field detection: unexpected response: {e}"
                        ))
                    })?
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
        }
    }

    pub fn location(&self) -> String {
        match &self.transport {
            Transport::Direct { url, .. } => url.clone(),
            Transport::ServiceProxy {
                ns, service, port, ..
            } => format!("{ns}/{service}:{port} (API-server proxy)"),
            Transport::Auto => "(undiscovered)".into(),
        }
    }

    pub(crate) async fn query(
        &self,
        scope: &LogScope,
        bearer_auth: &KubeBearerAuth,
    ) -> Result<Vec<LogEntry>, String> {
        let now = Timestamp::now();
        let start = Timestamp::from_second(now.as_second() - self.lookback_secs)
            .unwrap_or(Timestamp::UNIX_EPOCH);
        match self.backend {
            LogBackend::Loki => {
                let query = self.loki_filter_expr(scope);
                let start_ns = start.as_nanosecond().to_string();
                let end_ns = now.as_nanosecond().max(start.as_nanosecond()).to_string();
                let limit = self.limit.to_string();
                let params = [
                    ("query", query.as_str()),
                    ("start", start_ns.as_str()),
                    ("end", end_ns.as_str()),
                    ("limit", limit.as_str()),
                    ("direction", "backward"),
                ];
                let fut = self.fetch_get_text("/loki/api/v1/query_range", &params, bearer_auth);
                let text =
                    tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
                        .await
                        .map_err(|_| format!("query timed out after {QUERY_TIMEOUT_SECS}s"))?
                        .map_err(FetchError::into_message)?;
                parse_loki_query_response(&text, &self.fields, true)
            }
            LogBackend::VictoriaLogs | LogBackend::Auto => {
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

                let fut = self.fetch_text("/select/logsql/query", &params, bearer_auth);
                let text =
                    tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
                        .await
                        .map_err(|_| format!("query timed out after {QUERY_TIMEOUT_SECS}s"))?
                        .map_err(FetchError::into_message)?;

                let mut entries: Vec<LogEntry> = text
                    .lines()
                    .filter_map(|l| parse_entry(l, &self.fields))
                    .collect();
                entries.reverse();
                Ok(entries)
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn tail(
        &self,
        scope: &LogScope,
        bearer_auth: &KubeBearerAuth,
    ) -> Result<LogTail, String> {
        self.tail_from(scope, None, false, bearer_auth).await
    }

    pub(crate) async fn tail_from(
        &self,
        scope: &LogScope,
        since_nanos: Option<i128>,
        delay_initial: bool,
        bearer_auth: &KubeBearerAuth,
    ) -> Result<LogTail, String> {
        if self.backend == LogBackend::Loki {
            if matches!(self.transport, Transport::Auto) {
                return Err("provider not discovered yet".into());
            }
            let now_ns = Timestamp::now().as_nanosecond();
            let poll_start = match since_nanos {
                Some(since) => since
                    .saturating_add(1)
                    .max(now_ns.saturating_sub(LOKI_TAIL_OVERLAP_NS)),
                None => now_ns.saturating_sub(LOKI_TAIL_OVERLAP_NS),
            };
            let next_poll = if delay_initial {
                tokio::time::Instant::now() + LOKI_POLL_MIN_INTERVAL
            } else {
                tokio::time::Instant::now()
            };
            let state = LokiPollState {
                provider: self.clone(),
                bearer_auth: bearer_auth.clone(),
                query: self.loki_filter_expr(scope),
                limit: self.limit,
                poll_start,
                min_nanos: since_nanos.map_or(i128::MIN, |s| s.saturating_add(1)),
                newest_emitted_nanos: since_nanos.unwrap_or(i128::MIN),
                seen: std::collections::BTreeMap::new(),
                poll_interval: LOKI_POLL_MIN_INTERVAL,
                next_poll,
                consecutive_errors: 0,
            };
            return Ok(LogTail {
                source: TailSource::LokiPoll(Box::new(state)),
                pending: std::collections::VecDeque::new(),
                fields: self.fields.clone(),
            });
        }

        let query = self.filter_expr(scope);
        let params = [("query", query.as_str())];
        let connect = async {
            match &self.transport {
                Transport::Direct { url, auth } => {
                    let resp = self
                        .post_direct(url, *auth, "/select/logsql/tail", &params, bearer_auth)
                        .await
                        .map_err(FetchError::into_message)?;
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

    async fn fetch_get_text(
        &self,
        path: &str,
        params: &[(&str, &str)],
        bearer_auth: &KubeBearerAuth,
    ) -> Result<String, FetchError> {
        let auth_header = self.resolve_transport_auth(bearer_auth).await?;
        self.fetch_get_text_with_auth(path, params, auth_header)
            .await
    }

    async fn fetch_get_text_with_auth(
        &self,
        path: &str,
        params: &[(&str, &str)],
        auth_header: Option<http::HeaderValue>,
    ) -> Result<String, FetchError> {
        match &self.transport {
            Transport::Direct { url, .. } => {
                let resp = self
                    .get_direct_with_auth(url, path, params, auth_header)
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                    return Err(FetchError::Http {
                        status,
                        message: http_error(status, &body),
                    });
                }
                let body = read_bounded_body(resp.into_body(), MAX_RESPONSE_BYTES)
                    .await
                    .map_err(FetchError::Other)?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            Transport::ServiceProxy { client, .. } => {
                let req = self
                    .proxy_get_request(path, params)
                    .map_err(FetchError::Other)?;
                let resp = client
                    .send(req.map(kube::client::Body::from))
                    .await
                    .map_err(|e| FetchError::Other(format!("{}: {e}", self.location())))?;
                let status = resp.status();
                if !status.is_success() {
                    let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                    return Err(FetchError::Http {
                        status,
                        message: format!("{}: {}", self.location(), http_error(status, &body)),
                    });
                }
                let body = read_bounded_body(resp.into_body(), MAX_RESPONSE_BYTES)
                    .await
                    .map_err(|e| FetchError::Other(format!("{}: {e}", self.location())))?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            Transport::Auto => Err(FetchError::Other("provider not discovered yet".into())),
        }
    }

    async fn get_direct_with_auth(
        &self,
        base: &str,
        path: &str,
        params: &[(&str, &str)],
        auth_header: Option<http::HeaderValue>,
    ) -> Result<hyper::Response<hyper::body::Incoming>, FetchError> {
        let (url, req) =
            build_direct_get_request_with_auth(base, &self.headers, path, params, auth_header)?;
        send_direct_request(req, &url)
            .await
            .map_err(FetchError::Other)
    }

    fn proxy_get_request(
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
        let qs = form_body(params);
        let uri = if qs.is_empty() {
            format!("/api/v1/namespaces/{ns}/services/{service}:{port}/proxy{path}")
        } else {
            format!("/api/v1/namespaces/{ns}/services/{service}:{port}/proxy{path}?{qs}")
        };
        let mut req = http::Request::get(uri);
        for (name, value) in &self.headers {
            if is_sensitive_header(name) {
                continue;
            }
            req = req.header(name.as_str(), value.as_str());
        }
        req.body(Vec::new())
            .map_err(|e| format!("building request: {e}"))
    }

    async fn fetch_text(
        &self,
        path: &str,
        params: &[(&str, &str)],
        bearer_auth: &KubeBearerAuth,
    ) -> Result<String, FetchError> {
        let auth_header = self.resolve_transport_auth(bearer_auth).await?;
        self.fetch_text_with_auth(path, params, auth_header).await
    }

    async fn fetch_text_with_auth(
        &self,
        path: &str,
        params: &[(&str, &str)],
        auth_header: Option<http::HeaderValue>,
    ) -> Result<String, FetchError> {
        match &self.transport {
            Transport::Direct { url, .. } => {
                let resp = self
                    .post_direct_with_auth(url, path, params, auth_header)
                    .await?;
                let status = resp.status();
                if !status.is_success() {
                    let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                    return Err(FetchError::Http {
                        status,
                        message: http_error(status, &body),
                    });
                }
                let body = read_bounded_body(resp.into_body(), MAX_RESPONSE_BYTES)
                    .await
                    .map_err(FetchError::Other)?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            Transport::ServiceProxy { client, .. } => {
                let req = self
                    .proxy_request(path, params)
                    .map_err(FetchError::Other)?;
                let resp = client
                    .send(req.map(kube::client::Body::from))
                    .await
                    .map_err(|e| FetchError::Other(format!("{}: {e}", self.location())))?;
                let status = resp.status();
                if !status.is_success() {
                    let body = read_error_body(resp.into_body(), MAX_ERROR_BODY_BYTES).await;
                    return Err(FetchError::Http {
                        status,
                        message: format!("{}: {}", self.location(), http_error(status, &body)),
                    });
                }
                let body = read_bounded_body(resp.into_body(), MAX_RESPONSE_BYTES)
                    .await
                    .map_err(|e| FetchError::Other(format!("{}: {e}", self.location())))?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            Transport::Auto => Err(FetchError::Other("provider not discovered yet".into())),
        }
    }

    async fn post_direct(
        &self,
        base: &str,
        auth: DirectAuth,
        path: &str,
        params: &[(&str, &str)],
        bearer_auth: &KubeBearerAuth,
    ) -> Result<hyper::Response<hyper::body::Incoming>, FetchError> {
        let auth_header = resolve_direct_auth_header_with_timeout(base, auth, bearer_auth).await?;
        self.post_direct_with_auth(base, path, params, auth_header)
            .await
    }

    async fn post_direct_with_auth(
        &self,
        base: &str,
        path: &str,
        params: &[(&str, &str)],
        auth_header: Option<http::HeaderValue>,
    ) -> Result<hyper::Response<hyper::body::Incoming>, FetchError> {
        let (url, req) =
            build_direct_post_request_with_auth(base, &self.headers, path, params, auth_header)?;
        send_direct_request(req, &url)
            .await
            .map_err(FetchError::Other)
    }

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

async fn resolve_direct_auth_header(
    base: &str,
    auth: DirectAuth,
    bearer_auth: &KubeBearerAuth,
) -> Result<Option<http::HeaderValue>, FetchError> {
    match auth {
        DirectAuth::None => Ok(None),
        DirectAuth::Kubeconfig => {
            if !base.starts_with("https://") {
                return Err(FetchError::Auth(
                    "auth = \"kubeconfig\" requires an https:// url".into(),
                ));
            }
            bearer_auth
                .header()
                .await
                .map(Some)
                .map_err(FetchError::Auth)
        }
    }
}

async fn resolve_direct_auth_header_with_timeout(
    base: &str,
    auth: DirectAuth,
    bearer_auth: &KubeBearerAuth,
) -> Result<Option<http::HeaderValue>, FetchError> {
    tokio::time::timeout(
        AUTH_TIMEOUT,
        resolve_direct_auth_header(base, auth, bearer_auth),
    )
    .await
    .map_err(|_| {
        FetchError::Auth(format!(
            "authentication timed out after {}s",
            AUTH_TIMEOUT.as_secs()
        ))
    })?
}

fn build_direct_get_request_with_auth(
    base: &str,
    headers: &[(String, String)],
    path: &str,
    params: &[(&str, &str)],
    auth_header: Option<http::HeaderValue>,
) -> Result<(String, hyper::Request<Full<Bytes>>), FetchError> {
    let qs = form_body(params);
    let url = if qs.is_empty() {
        format!("{base}{path}")
    } else {
        format!("{base}{path}?{qs}")
    };
    let mut req = hyper::Request::get(&url);
    for (name, value) in headers {
        req = req.header(name.as_str(), value.as_str());
    }
    if let Some(auth_header) = auth_header {
        req = req.header(http::header::AUTHORIZATION, auth_header);
    }
    let req = req
        .body(Full::new(Bytes::new()))
        .map_err(|e| FetchError::Other(format!("building request: {e}")))?;
    Ok((url, req))
}

#[cfg(test)]
async fn build_direct_get_request(
    base: &str,
    auth: DirectAuth,
    headers: &[(String, String)],
    path: &str,
    params: &[(&str, &str)],
    bearer_auth: &KubeBearerAuth,
) -> Result<(String, hyper::Request<Full<Bytes>>), FetchError> {
    let auth_header = resolve_direct_auth_header(base, auth, bearer_auth).await?;
    build_direct_get_request_with_auth(base, headers, path, params, auth_header)
}

fn build_direct_post_request_with_auth(
    base: &str,
    headers: &[(String, String)],
    path: &str,
    params: &[(&str, &str)],
    auth_header: Option<http::HeaderValue>,
) -> Result<(String, hyper::Request<Full<Bytes>>), FetchError> {
    let url = format!("{base}{path}");
    let mut req = hyper::Request::post(&url).header(
        http::header::CONTENT_TYPE,
        "application/x-www-form-urlencoded",
    );
    for (name, value) in headers {
        req = req.header(name.as_str(), value.as_str());
    }
    if let Some(auth_header) = auth_header {
        req = req.header(http::header::AUTHORIZATION, auth_header);
    }
    let req = req
        .body(Full::new(Bytes::from(form_body(params))))
        .map_err(|e| FetchError::Other(format!("building request: {e}")))?;
    Ok((url, req))
}

#[cfg(test)]
async fn build_direct_post_request(
    base: &str,
    auth: DirectAuth,
    headers: &[(String, String)],
    path: &str,
    params: &[(&str, &str)],
    bearer_auth: &KubeBearerAuth,
) -> Result<(String, hyper::Request<Full<Bytes>>), FetchError> {
    let auth_header = resolve_direct_auth_header(base, auth, bearer_auth).await?;
    build_direct_post_request_with_auth(base, headers, path, params, auth_header)
}

type DirectHttpClient = hyper_util::client::legacy::Client<
    hyper_timeout::TimeoutConnector<ProxyConnector>,
    Full<Bytes>,
>;

type SingleIo = hyper_rustls::MaybeHttpsStream<hyper_util::rt::TokioIo<tokio::net::TcpStream>>;

struct ProviderStream {
    io: Box<hyper_rustls::MaybeHttpsStream<SingleIo>>,
    proxied: bool,
}

impl ProviderStream {
    fn single(io: SingleIo, proxied: bool) -> Self {
        Self {
            io: Box::new(hyper_rustls::MaybeHttpsStream::Http(io)),
            proxied,
        }
    }

    fn nested(io: hyper_rustls::MaybeHttpsStream<SingleIo>) -> Self {
        Self {
            io: Box::new(io),
            proxied: false,
        }
    }
}

impl hyper::rt::Read for ProviderStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.io).poll_read(cx, buf)
    }
}

impl hyper::rt::Write for ProviderStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut *self.io).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.io).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.io).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut *self.io).poll_write_vectored(cx, bufs)
    }
}

impl hyper_util::client::legacy::connect::Connection for ProviderStream {
    fn connected(&self) -> hyper_util::client::legacy::connect::Connected {
        let info = self.io.connected();
        if self.proxied { info.proxy(true) } else { info }
    }
}

#[derive(Clone)]
struct ProxyConnector {
    http: hyper_util::client::legacy::connect::HttpConnector,
    tls: rustls::ClientConfig,
}

impl ProxyConnector {
    fn new() -> Result<Self, String> {
        use hyper_rustls::ConfigBuilderExt;

        let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("configuring TLS protocol versions: {e}"))?
        .with_native_roots()
        .map_err(|e| format!("loading system TLS roots: {e}"))?
        .with_no_client_auth();
        let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
        http.enforce_http(false);
        Ok(Self { http, tls })
    }
}

fn ensure_target_port(dst: &http::Uri) -> Result<http::Uri, String> {
    if dst.port_u16().is_some() {
        return Ok(dst.clone());
    }
    let default_port = if dst.scheme() == Some(&http::uri::Scheme::HTTPS) {
        443
    } else {
        80
    };
    let scheme = dst
        .scheme_str()
        .ok_or_else(|| "target URL is missing a scheme".to_string())?;
    let host = dst
        .host()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "target URL is missing a host".to_string())?;
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let path = dst.path_and_query().map_or("", |pq| pq.as_str());
    format!("{scheme}://{host_part}:{default_port}{path}")
        .parse::<http::Uri>()
        .map_err(|e| format!("building target URL: {e}"))
}

impl tower::Service<http::Uri> for ProxyConnector {
    type Response = ProviderStream;
    type Error = tower::BoxError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.http.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, dst: http::Uri) -> Self::Future {
        use hyper_util::client::legacy::connect::proxy::{SocksV5, Tunnel};
        use tower::ServiceExt;

        let http = self.http.clone();
        let tls = self.tls.clone();
        Box::pin(async move {
            let dst_is_https = match dst.scheme() {
                Some(scheme) if scheme == &http::uri::Scheme::HTTPS => true,
                Some(scheme) if scheme == &http::uri::Scheme::HTTP => false,
                Some(scheme) => return Err(format!("unsupported scheme {scheme}").into()),
                None => return Err("missing scheme".into()),
            };

            match crate::k8s::proxy::resolve_env(&dst)? {
                None => {
                    let connector = hyper_rustls::HttpsConnectorBuilder::new()
                        .with_tls_config(tls)
                        .https_or_http()
                        .enable_http1()
                        .wrap_connector(http);
                    let io = connector.oneshot(dst).await?;
                    Ok(ProviderStream::single(io, false))
                }
                Some(proxy)
                    if proxy.scheme_str().is_some_and(|s| {
                        s.eq_ignore_ascii_case("socks5") || s.eq_ignore_ascii_case("socks5h")
                    }) =>
                {
                    let normalized = crate::k8s::proxy::normalize_socks5_proxy(&proxy)?;
                    let socks = crate::k8s::proxy::socks5_with_auth(
                        &proxy,
                        SocksV5::new(normalized, http),
                    )?;
                    // `hyper-util`'s `SocksV5::call` defaults omitted target ports to 443 even for `http://`.
                    let target = ensure_target_port(&dst)?;
                    let connector = hyper_rustls::HttpsConnectorBuilder::new()
                        .with_tls_config(tls)
                        .https_or_http()
                        .enable_http1()
                        .wrap_connector(socks);
                    let io = connector.oneshot(target).await?;
                    Ok(ProviderStream::single(io, false))
                }
                Some(proxy)
                    if proxy
                        .scheme_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("http")) =>
                {
                    let clean = crate::k8s::proxy::strip_userinfo(&proxy)?;
                    if dst_is_https {
                        let tunnel =
                            crate::k8s::proxy::tunnel_with_auth(&proxy, Tunnel::new(clean, http))?;
                        let connector = hyper_rustls::HttpsConnectorBuilder::new()
                            .with_tls_config(tls)
                            .https_only()
                            .enable_http1()
                            .wrap_connector(tunnel);
                        let io = connector.oneshot(dst).await?;
                        Ok(ProviderStream::single(io, false))
                    } else {
                        let io = http.oneshot(clean).await?;
                        Ok(ProviderStream::single(
                            hyper_rustls::MaybeHttpsStream::Http(io),
                            true,
                        ))
                    }
                }
                Some(proxy)
                    if proxy
                        .scheme_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("https")) =>
                {
                    let clean = crate::k8s::proxy::strip_userinfo(&proxy)?;
                    let proxy_https = hyper_rustls::HttpsConnectorBuilder::new()
                        .with_tls_config(tls.clone())
                        .https_only()
                        .enable_http1()
                        .wrap_connector(http);
                    if dst_is_https {
                        let tunnel = crate::k8s::proxy::tunnel_with_auth(
                            &proxy,
                            Tunnel::new(clean, proxy_https),
                        )?;
                        let connector = hyper_rustls::HttpsConnectorBuilder::new()
                            .with_tls_config(tls)
                            .https_only()
                            .enable_http1()
                            .wrap_connector(tunnel);
                        let io = connector.oneshot(dst).await?;
                        Ok(ProviderStream::nested(io))
                    } else {
                        let io = proxy_https.oneshot(clean).await?;
                        Ok(ProviderStream::single(io, true))
                    }
                }
                Some(proxy) => {
                    Err(format!("unsupported proxy protocol: {:?}", proxy.scheme_str()).into())
                }
            }
        })
    }
}

fn direct_client() -> Result<DirectHttpClient, String> {
    static CLIENT: std::sync::OnceLock<Result<DirectHttpClient, String>> =
        std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let mut connector = hyper_timeout::TimeoutConnector::new(ProxyConnector::new()?);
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

fn parse_direct_url(section: &str, raw: &str) -> Result<Option<String>, String> {
    let url = raw.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return Ok(None);
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(format!(
            "{section}: url must start with http:// or https:// (or be omitted for autodiscovery)"
        ));
    }
    let uri = url
        .parse::<http::Uri>()
        .map_err(|_| format!("{section}: url is not a valid HTTP/HTTPS URL"))?;
    let Some(authority) = uri.authority() else {
        return Err(format!("{section}: url is missing a host"));
    };
    if authority.as_str().contains('@') {
        return Err(format!(
            "{section}: url must not contain credentials (userinfo); configure [{section}.headers] instead"
        ));
    }
    if uri.host().is_none_or(str::is_empty) {
        return Err(format!("{section}: url is missing a host"));
    }
    Ok(Some(url))
}

async fn send_direct_request(
    mut req: hyper::Request<Full<Bytes>>,
    url: &str,
) -> Result<hyper::Response<hyper::body::Incoming>, String> {
    if req
        .uri()
        .authority()
        .is_some_and(|authority| authority.as_str().contains('@'))
    {
        return Err(
            "provider URL must not contain credentials (userinfo); configure provider headers instead"
                .into(),
        );
    }
    let client = direct_client()?;
    let proxy = crate::k8s::proxy::resolve_env(req.uri()).map_err(|e| format!("{url}: {e}"))?;
    if req.uri().scheme() == Some(&http::uri::Scheme::HTTP)
        && let Some(proxy) = proxy
        && proxy
            .scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https"))
        && let Some(auth) =
            crate::k8s::proxy::basic_auth_header(&proxy).map_err(|e| format!("{url}: {e}"))?
    {
        req.headers_mut()
            .entry(http::header::PROXY_AUTHORIZATION)
            .or_insert(auth);
    }
    client
        .request(req)
        .await
        .map_err(|e| format!("{url}: {:#}", anyhow::Error::from(e)))
}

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

// Form-urlencode `params`. Scoped helper: the serializer holds a non-`Send`
// encoder, so it must never be held across an await.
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

pub struct LogTail {
    source: TailSource,
    pending: std::collections::VecDeque<LogEntry>,
    fields: Fields,
}

enum TailSource {
    Http {
        body: hyper::body::Incoming,
        buf: Vec<u8>,
    },
    Proxy {
        body: kube::client::Body,
        buf: Vec<u8>,
    },
    LokiPoll(Box<LokiPollState>),
}

type LokiDedupKey = (i128, String, String, String);

struct LokiPollState {
    provider: LogProvider,
    bearer_auth: KubeBearerAuth,
    query: String,
    limit: usize,
    poll_start: i128,
    min_nanos: i128,
    newest_emitted_nanos: i128,
    seen: std::collections::BTreeMap<LokiDedupKey, usize>,
    poll_interval: std::time::Duration,
    next_poll: tokio::time::Instant,
    consecutive_errors: u32,
}

impl LokiPollState {
    async fn poll_once(
        &mut self,
        fields: &Fields,
        pending: &mut std::collections::VecDeque<LogEntry>,
    ) -> Result<(), String> {
        tokio::time::sleep_until(self.next_poll).await;

        let now_ns = Timestamp::now().as_nanosecond();
        let start_ns = self.poll_start;
        let end_ns = now_ns.max(start_ns);
        let start_str = start_ns.to_string();
        let end_str = end_ns.to_string();
        let limit_str = self.limit.to_string();
        let params = [
            ("query", self.query.as_str()),
            ("start", start_str.as_str()),
            ("end", end_str.as_str()),
            ("limit", limit_str.as_str()),
            ("direction", "forward"),
        ];

        let res = match self
            .provider
            .resolve_transport_auth(&self.bearer_auth)
            .await
        {
            Ok(auth_header) => {
                let fut = self.provider.fetch_get_text_with_auth(
                    "/loki/api/v1/query_range",
                    &params,
                    auth_header,
                );
                match tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
                    .await
                {
                    Ok(r) => r,
                    Err(_) => Err(FetchError::Other(format!(
                        "query timed out after {QUERY_TIMEOUT_SECS}s"
                    ))),
                }
            }
            Err(err) => Err(err),
        };

        let text = match res {
            Ok(text) => text,
            Err(err) => {
                if !err.is_retryable() {
                    return Err(err.into_message());
                }
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                if self.consecutive_errors >= LOKI_MAX_CONSECUTIVE_ERRORS {
                    return Err(err.into_message());
                }
                let shift = self.consecutive_errors.min(4);
                let backoff = LOKI_POLL_MIN_INTERVAL
                    .saturating_mul(1u32 << shift)
                    .min(std::time::Duration::from_secs(16));
                self.next_poll = tokio::time::Instant::now() + backoff;
                return Ok(());
            }
        };

        let entries = parse_loki_query_response(&text, fields, false)?;
        self.consecutive_errors = 0;
        let delay = self.filter_and_advance(entries, now_ns, pending);
        self.next_poll = tokio::time::Instant::now() + delay;
        Ok(())
    }

    fn filter_and_advance(
        &mut self,
        entries: Vec<LogEntry>,
        now_ns: i128,
        pending: &mut std::collections::VecDeque<LogEntry>,
    ) -> std::time::Duration {
        let raw_count = entries.len();
        let mut emitted = 0usize;
        let mut batch_max_nanos: Option<i128> = None;
        let mut batch_counts: std::collections::HashMap<LokiDedupKey, usize> =
            std::collections::HashMap::new();

        for entry in entries {
            if let Some(n) = entry.nanos {
                batch_max_nanos = Some(batch_max_nanos.map_or(n, |m| m.max(n)));
                if n < self.min_nanos {
                    continue;
                }
                let key = (
                    n,
                    entry.pod.clone(),
                    entry.container.clone(),
                    entry.msg.clone(),
                );
                let seen_in_batch = batch_counts.entry(key.clone()).or_insert(0);
                *seen_in_batch += 1;
                let already = self.seen.get(&key).copied().unwrap_or(0);
                if *seen_in_batch <= already {
                    continue;
                }
                if !self.seen.contains_key(&key) {
                    while self.seen.len() >= LOKI_MAX_SEEN_ENTRIES {
                        let Some(((evicted_ns, _, _, _), _)) = self.seen.pop_first() else {
                            break;
                        };
                        let floor = evicted_ns.saturating_add(1);
                        self.poll_start = self.poll_start.max(floor);
                        self.min_nanos = self.min_nanos.max(floor);
                    }
                }
                self.seen.insert(key, *seen_in_batch);
                self.newest_emitted_nanos = self.newest_emitted_nanos.max(n);
            }
            pending.push_back(entry);
            emitted += 1;
        }

        let delay = if emitted > 0 {
            if self.newest_emitted_nanos != i128::MIN {
                self.poll_start = self.poll_start.max(
                    self.newest_emitted_nanos
                        .saturating_sub(LOKI_TAIL_OVERLAP_NS),
                );
            }
            self.poll_interval = LOKI_POLL_MIN_INTERVAL;
            if raw_count >= self.limit {
                LOKI_POLL_CATCHUP_INTERVAL
            } else {
                self.poll_interval
            }
        } else if raw_count >= self.limit {
            if let Some(advance) = batch_max_nanos
                .or((self.newest_emitted_nanos != i128::MIN).then_some(self.newest_emitted_nanos))
            {
                self.poll_start = self.poll_start.max(advance.saturating_add(1));
            }
            LOKI_POLL_CATCHUP_INTERVAL
        } else {
            self.poll_start = self
                .poll_start
                .max(now_ns.saturating_sub(LOKI_TAIL_IDLE_LOOKBACK_NS));
            self.poll_interval = (self.poll_interval * 2).min(LOKI_POLL_MAX_INTERVAL);
            self.poll_interval
        };

        self.seen =
            self.seen
                .split_off(&(self.poll_start, String::new(), String::new(), String::new()));
        delay
    }
}

fn parse_loki_labels_response(text: &str) -> Result<std::collections::HashSet<String>, String> {
    let root: Value = serde_json::from_str(text)
        .map_err(|e| format!("field detection: unexpected response: {e}"))?;
    let Some(obj) = root.as_object() else {
        return Err("field detection: unexpected Loki response (expected JSON object)".into());
    };
    match obj.get("status").and_then(Value::as_str) {
        Some("success") => {}
        Some("error") => {
            let detail = obj
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let detail: String = detail.trim().chars().take(200).collect();
            return Err(format!("Loki label query failed: {detail}"));
        }
        other => {
            return Err(format!("field detection: unexpected Loki status {other:?}"));
        }
    }
    let names = obj
        .get("data")
        .and_then(Value::as_array)
        .map(|vals| {
            vals.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(names)
}

// Parse Loki's `GET /loki/api/v1/query_range` streams response into
// chronologically sorted (oldest-first) [`LogEntry`] records.
//
// When `reverse_each_stream` is true (`direction=backward`), each stream's
// `values` array is read in reverse so ties at identical nanosecond
// timestamps keep their original chronological order under stable sort.
fn parse_loki_query_response(
    text: &str,
    fields: &Fields,
    reverse_each_stream: bool,
) -> Result<Vec<LogEntry>, String> {
    let root: Value =
        serde_json::from_str(text).map_err(|e| format!("Loki: unexpected response: {e}"))?;
    let Some(obj) = root.as_object() else {
        return Err("Loki: unexpected response (expected JSON object)".into());
    };
    match obj.get("status").and_then(Value::as_str) {
        Some("success") => {}
        Some("error") => {
            let detail = obj
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let detail: String = detail.trim().chars().take(200).collect();
            return Err(format!("Loki query failed: {detail}"));
        }
        other => return Err(format!("Loki: unexpected response status {other:?}")),
    }

    let Some(data) = obj.get("data").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    if let Some(result_type) = data.get("resultType").and_then(Value::as_str)
        && result_type != "streams"
    {
        return Err(format!(
            "Loki: expected streams resultType, got {result_type:?}"
        ));
    }
    let Some(streams) = data.get("result").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };

    let mut entries = Vec::new();
    for stream_obj in streams {
        let Some(stream_map) = stream_obj.as_object() else {
            continue;
        };
        let labels = stream_map.get("stream").and_then(Value::as_object);
        let pod = labels
            .and_then(|m| m.get(&fields.pod))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let container = labels
            .and_then(|m| m.get(&fields.container))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(values) = stream_map.get("values").and_then(Value::as_array) else {
            continue;
        };
        let mut push_pair = |pair: &Value| {
            let Some(arr) = pair.as_array() else {
                return;
            };
            let (Some(ts_str), Some(line_str)) = (
                arr.first().and_then(Value::as_str),
                arr.get(1).and_then(Value::as_str),
            ) else {
                return;
            };
            let nanos = ts_str.parse::<i128>().ok();
            let time = nanos
                .and_then(|n| Timestamp::from_nanosecond(n).ok())
                .map(|t| t.to_string())
                .unwrap_or_else(|| ts_str.to_string());
            entries.push(LogEntry {
                time,
                nanos,
                msg: line_str.trim_end_matches('\n').to_string(),
                pod: pod.to_string(),
                container: container.to_string(),
            });
        };
        if reverse_each_stream {
            for pair in values.iter().rev() {
                push_pair(pair);
            }
        } else {
            for pair in values {
                push_pair(pair);
            }
        }
    }

    entries.sort_by_key(|e| e.nanos.unwrap_or(i128::MIN));
    Ok(entries)
}

impl LogTail {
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
                TailSource::LokiPoll(state) => {
                    state.poll_once(&self.fields, &mut self.pending).await?;
                    false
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

const MSG_FIELD: &str = "_msg";
const TIME_FIELD: &str = "_time";

#[cfg(feature = "bench")]
pub fn bench_parse_entry(line: &str) -> Option<LogEntry> {
    parse_entry(line, &Fields::default())
}

// Parse one JSON-line record into a [`LogEntry`] using the configured field
// names. Records without a `_msg` (e.g. keep-alives) are dropped.
fn parse_entry(line: &str, fields: &Fields) -> Option<LogEntry> {
    use serde::de::DeserializeSeed;

    let mut de = serde_json::Deserializer::from_str(line);
    let entry = EntrySeed(fields).deserialize(&mut de).ok()??;
    // A record with trailing content is malformed; `from_str` rejected it too.
    de.end().ok()?;
    Some(entry)
}

struct EntrySeed<'a>(&'a Fields);

impl<'de> serde::de::DeserializeSeed<'de> for EntrySeed<'_> {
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

// Label selectors that identify a Prometheus-compatible query service across
// common installs: the VictoriaMetrics k8s-stack / operator (`vmsingle`), the
// single-node Helm chart, and kube-prometheus-stack Prometheus.
const METRICS_DISCOVERY_SELECTORS: &[&str] = &[
    "app.kubernetes.io/name=vmsingle",
    "app.kubernetes.io/name=victoria-metrics-single",
    "app.kubernetes.io/name=prometheus",
    "operated-prometheus=true",
];

pub const DEFAULT_METRICS_WINDOW: &str = "7d";
const DEFAULT_METRICS_STEP: &str = "5m";
const DEFAULT_HEADROOM: u32 = 15;

#[derive(Clone)]
pub struct MetricsProvider {
    transport: Transport,
    headers: Vec<(String, String)>,
    pub window: String,
    pub step: String,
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

    let url = match parse_direct_url("providers.metrics", &cfg.url) {
        Ok(url) => url,
        Err(warning) => {
            warnings.push(warning);
            return (None, warnings);
        }
    };
    let Some(auth) = compile_auth(
        "providers.metrics",
        cfg.auth.as_deref(),
        url.as_deref().unwrap_or(""),
        &cfg.headers,
        &mut warnings,
    ) else {
        return (None, warnings);
    };
    let transport = match url {
        None => Transport::Auto,
        Some(url) => Transport::Direct { url, auth },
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

#[cfg(any(test, feature = "bench"))]
fn pick_metrics_service(services: &[Service]) -> Result<Option<(String, String, i32)>, String> {
    pick_service_by_port(
        services,
        "Prometheus/VictoriaMetrics",
        "metrics",
        choose_metrics_port,
        |_| true,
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

#[derive(Clone)]
pub(crate) struct PreparedMetricsAuth(Option<http::HeaderValue>);

impl MetricsProvider {
    pub fn needs_discovery(&self) -> bool {
        matches!(self.transport, Transport::Auto)
    }

    pub fn location(&self) -> String {
        match &self.transport {
            Transport::Direct { url, .. } => url.clone(),
            Transport::ServiceProxy {
                ns, service, port, ..
            } => format!("{ns}/{service}:{port} (API-server proxy)"),
            Transport::Auto => "autodiscover".into(),
        }
    }

    pub(crate) async fn prepare_auth(
        &self,
        bearer_auth: &KubeBearerAuth,
    ) -> Result<PreparedMetricsAuth, String> {
        match &self.transport {
            Transport::Direct { url, auth } => {
                resolve_direct_auth_header_with_timeout(url, *auth, bearer_auth)
                    .await
                    .map(PreparedMetricsAuth)
                    .map_err(FetchError::into_message)
            }
            Transport::ServiceProxy { .. } | Transport::Auto => Ok(PreparedMetricsAuth(None)),
        }
    }

    pub(crate) async fn query_with_auth(
        &self,
        promql: &str,
        prepared: &PreparedMetricsAuth,
    ) -> Result<Option<f64>, String> {
        let fut = self.fetch_query_with_auth(promql, prepared);
        let body = tokio::time::timeout(std::time::Duration::from_secs(QUERY_TIMEOUT_SECS), fut)
            .await
            .map_err(|_| format!("query timed out after {QUERY_TIMEOUT_SECS}s"))??;
        Ok(crate::rightsize::scalar_from_query(&body))
    }

    #[cfg(test)]
    pub(crate) async fn query(
        &self,
        promql: &str,
        bearer_auth: &KubeBearerAuth,
    ) -> Result<Option<f64>, String> {
        let prepared = self.prepare_auth(bearer_auth).await?;
        self.query_with_auth(promql, &prepared).await
    }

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

    async fn fetch_query_with_auth(
        &self,
        promql: &str,
        prepared: &PreparedMetricsAuth,
    ) -> Result<String, String> {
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
            Transport::Direct { url, auth } => {
                let auth_header = match auth {
                    DirectAuth::None => None,
                    DirectAuth::Kubeconfig => {
                        if !url.starts_with("https://") {
                            return Err("auth = \"kubeconfig\" requires an https:// url".into());
                        }
                        let Some(header) = prepared.0.clone() else {
                            return Err("kubeconfig bearer token unavailable".into());
                        };
                        Some(header)
                    }
                };
                let (full, req) = build_direct_post_request_with_auth(
                    url,
                    &self.headers,
                    "/api/v1/query",
                    &params,
                    auth_header,
                )
                .map_err(FetchError::into_message)?;
                let resp = send_direct_request(req, &full).await?;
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
    use crate::legacy_tls::KubeBearerAuth;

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
        assert_eq!(p.lookback_secs, 4 * 3600);
    }

    #[test]
    fn explicit_fields_pin_the_mapping_and_defaults_detect() {
        let p = provider();
        assert!(p.needs_field_detection());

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

        let f = pick_fields(&set(&[
            "kubernetes.pod_namespace",
            "kubernetes.pod_name",
            "kubernetes.container_name",
            "stream",
        ]))
        .unwrap();
        assert_eq!(f.namespace, "kubernetes.pod_namespace");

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

        let f = pick_fields(&set(&[
            "k8s.namespace.name",
            "k8s.pod.name",
            "k8s.container.name",
        ]))
        .unwrap();
        assert_eq!(f.pod, "k8s.pod.name");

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
        assert_eq!(p.location(), "http://localhost:9428");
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
        let (p, w) = compile(Some(&cfg("type = \"splunk\"\nurl = \"https://x\"")));
        assert!(p.is_none());
        assert!(w[0].contains("unsupported type"), "{w:?}");
        assert!(w[0].contains("\"loki\""), "{w:?}");

        let (p, w) = compile(Some(&cfg(
            "type = \"victorialogs\"\nurl = \"vlogs.example.com\"",
        )));
        assert!(p.is_none());
        assert!(w[0].contains("http://"), "{w:?}");

        let (p, w) = compile(Some(&cfg("type = \"loki\"\nurl = \"loki.example.com\"")));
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

        let a = svc("monitoring", "z-svc", serde_json::json!([{"port": 9428}]));
        let b = svc("monitoring", "a-svc", serde_json::json!([{"port": 9428}]));
        assert_eq!(
            pick_service(&[a, b]),
            Ok(Some(("monitoring".into(), "a-svc".into(), 9428)))
        );

        let prod = svc("monitoring", "vlogs", serde_json::json!([{"port": 9428}]));
        let tenant = svc("a-tenant", "vlogs", serde_json::json!([{"port": 9428}]));
        let err = pick_service(&[prod, tenant]).unwrap_err();
        assert!(
            err.contains("a-tenant") && err.contains("monitoring"),
            "{err}"
        );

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
        let p = p.unwrap();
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
        assert_eq!(parse_lookback("45"), Ok(45));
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
        assert_eq!(parse_lookback("1.5"), Ok(2));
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
        assert_eq!(parse_lookback("1.025m"), Ok(62));
        assert_eq!(parse_lookback("0.5s0.5s"), Ok(1));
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

        assert!(parse_entry(r#"{"_time":"x"}"#, &fields()).is_none());
        assert!(parse_entry("not json", &fields()).is_none());
    }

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

    #[test]
    fn selective_visitor_matches_the_dom_it_replaced() {
        let cases = [
            r#"{"_time":"2026-07-13T06:41:47Z","_msg":"hello","kubernetes.pod_name":"api-1","kubernetes.container_name":"app"}"#,
            r#"{"_msg":"hi","_stream_id":"0000","extra":{"a":[1,2,{"b":null}]},"n":3,"kubernetes.pod_name":"p"}"#,
            r#"{"junk":[1,2,3,4,5],"_msg":"after","_time":"2026-07-13T06:41:47Z"}"#,
            r#"{"_time":"2026-07-13T06:41:47Z"}"#,
            r#"{"_msg":42}"#,
            r#"{"_msg":null}"#,
            r#"{"_msg":["a"]}"#,
            r#"{"_msg":{"nested":"x"}}"#,
            r#"{"_msg":"m","_time":7,"kubernetes.pod_name":null,"kubernetes.container_name":{"x":1}}"#,
            r#"{"_msg":"m","_time":"not-a-timestamp"}"#,
            r#"{"_msg":"line\n"}"#,
            r#"{"_msg":"line\n\n\n"}"#,
            r#"{"_msg":"keep\nthe middle\n"}"#,
            r#"{"_ms\u0067":"escaped key","kubernetes.pod_name":"p\u00e9"}"#,
            r#"{"_msg":"first","_msg":"second"}"#,
            r#"{"_msg":"first","_msg":9}"#,
            r#"{}"#,
            r#"[]"#,
            r#""bare string""#,
            r#"null"#,
            "not json",
            "",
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

        let doubled = Fields {
            namespace: "ns".into(),
            pod: "who".into(),
            container: "who".into(),
        };
        let line = r#"{"_msg":"m","who":"same"}"#;
        let e = parse_entry(line, &doubled).unwrap();
        assert_eq!((e.pod.as_str(), e.container.as_str()), ("same", "same"));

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

        consume_tail_chunk(&mut buf, b"tial", 1024, &f, &mut pending).unwrap();
        assert!(pending.is_empty());

        consume_tail_chunk(&mut buf, b"\"}\n", 1024, &f, &mut pending).unwrap();
        assert_eq!(pending.pop_front().unwrap().msg, "partial");
        assert!(buf.is_empty());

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

    #[test]
    fn compile_loki_defaults_and_full_config() {
        let (p, w) = compile(Some(&cfg("type = \"loki\"")));
        assert!(w.is_empty(), "{w:?}");
        let p = p.unwrap();
        assert_eq!(p.backend, LogBackend::Loki);
        assert_eq!(p.kind_label(), "loki");
        assert!(p.needs_discovery());
        assert!(p.needs_field_detection());
        assert_eq!(p.fields.namespace, "namespace");
        assert_eq!(p.fields.pod, "pod");
        assert_eq!(p.fields.container, "container");

        let (p, w) = compile(Some(&cfg(r#"
            type = "loki"
            url = "https://loki.example.com/"
            lookback = "2h"
            limit = 500
            [headers]
            Authorization = "Bearer tok"
            X-Scope-OrgID = "tenant-a"
            [fields]
            pod = "kubernetes_pod_name"
        "#)));
        assert!(w.is_empty(), "{w:?}");
        let p = p.unwrap();
        assert_eq!(p.location(), "https://loki.example.com");
        assert!(!p.needs_discovery());
        assert!(!p.needs_field_detection());
        assert_eq!(p.lookback_secs, 7200);
        assert_eq!(p.limit, 500);
        assert_eq!(p.fields.namespace, "namespace");
        assert_eq!(p.fields.pod, "kubernetes_pod_name");
        assert_eq!(p.fields.container, "container");
        assert_eq!(
            p.headers,
            vec![
                ("Authorization".into(), "Bearer tok".into()),
                ("X-Scope-OrgID".into(), "tenant-a".into()),
            ]
        );

        let (p, w) = compile(Some(&cfg(r#"
            type = "loki"
            [headers]
            Authorization = "Bearer secret"
            X-Scope-OrgID = "tenant-a"
        "#)));
        let p = p.unwrap();
        assert_eq!(p.headers, vec![("X-Scope-OrgID".into(), "tenant-a".into())]);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("autodiscovered"), "{w:?}");
    }

    #[test]
    fn loki_filter_expr_and_escaping() {
        let (p, w) = compile(Some(&cfg(
            "type = \"loki\"\nurl = \"https://loki.example.com\"",
        )));
        assert!(w.is_empty(), "{w:?}");
        let p = p.unwrap();

        assert_eq!(
            p.loki_filter_expr(&LogScope::Pod {
                ns: "prod".into(),
                pod: "api-1".into(),
                container: None,
            }),
            r#"{namespace="prod",pod="api-1"}"#
        );
        assert_eq!(
            p.loki_filter_expr(&LogScope::Pod {
                ns: "prod".into(),
                pod: "api-1".into(),
                container: Some("app".into()),
            }),
            r#"{namespace="prod",pod="api-1",container="app"}"#
        );
        assert_eq!(
            p.loki_filter_expr(&LogScope::Pods {
                ns: "prod".into(),
                pods: vec!["api.v1-0".into()],
            }),
            r#"{namespace="prod",pod="api.v1-0"}"#
        );
        assert_eq!(
            p.loki_filter_expr(&LogScope::Pods {
                ns: "prod".into(),
                pods: vec!["api.v1+0".into(), r#"web"(2)\x"#.into()],
            }),
            r#"{namespace="prod",pod=~"api\\.v1\\+0|web\"\\(2\\)\\\\x"}"#
        );
        assert_eq!(
            p.loki_filter_expr(&LogScope::Namespace {
                ns: "a\"b\\c\n".into(),
            }),
            r#"{namespace="a\"b\\c\n"}"#
        );

        // Dotted custom label names are quoted for Loki 3+ compatibility; classic stay bare.
        let (p_dotted, w) = compile(Some(&cfg(r#"
            type = "loki"
            url = "https://loki.example.com"
            [fields]
            namespace = "k8s.namespace.name"
            pod = "k8s.pod.name"
            container = "kubernetes_container_name"
        "#)));
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(
            p_dotted.unwrap().loki_filter_expr(&LogScope::Pod {
                ns: "prod".into(),
                pod: "api-1".into(),
                container: Some("app".into()),
            }),
            r#"{"k8s.namespace.name"="prod","k8s.pod.name"="api-1",kubernetes_container_name="app"}"#
        );
    }

    #[test]
    fn pick_loki_fields_matches_shipper_conventions() {
        let set = |names: &[&str]| -> std::collections::HashSet<String> {
            names.iter().map(|s| s.to_string()).collect()
        };

        let f = pick_loki_fields(&set(&[
            "namespace",
            "pod",
            "container",
            "kubernetes_pod_name",
        ]))
        .unwrap();
        assert_eq!(
            (f.namespace.as_str(), f.pod.as_str(), f.container.as_str()),
            ("namespace", "pod", "container")
        );

        let f = pick_loki_fields(&set(&[
            "kubernetes_namespace",
            "kubernetes_pod_name",
            "kubernetes_container_name",
        ]))
        .unwrap();
        assert_eq!(
            (f.namespace.as_str(), f.pod.as_str(), f.container.as_str()),
            (
                "kubernetes_namespace",
                "kubernetes_pod_name",
                "kubernetes_container_name"
            )
        );

        let f = pick_loki_fields(&set(&[
            "kubernetes_namespace_name",
            "kubernetes_pod_name",
            "kubernetes_container_name",
        ]))
        .unwrap();
        assert_eq!(f.namespace, "kubernetes_namespace_name");

        let f = pick_loki_fields(&set(&[
            "k8s_namespace_name",
            "k8s_pod_name",
            "k8s_container_name",
        ]))
        .unwrap();
        assert_eq!(f.pod, "k8s_pod_name");

        // Loki 3 dotted OTel labels.
        let f = pick_loki_fields(&set(&[
            "k8s.namespace.name",
            "k8s.pod.name",
            "k8s.container.name",
        ]))
        .unwrap();
        assert_eq!(f.pod, "k8s.pod.name");

        assert!(pick_loki_fields(&set(&["namespace", "pod"])).is_none());
        assert!(pick_loki_fields(&set(&[])).is_none());
    }

    #[test]
    fn parse_loki_query_response_orders_streams_and_handles_errors() {
        let loki_fields = Fields::default_for(LogBackend::Loki);
        let body = serde_json::json!({
            "status": "success",
            "data": {
                "resultType": "streams",
                "result": [
                    {
                        "stream": {"namespace": "prod", "pod": "api-1", "container": "app"},
                        "values": [
                            ["1700000003000000000", "line-3\n"],
                            ["1700000001000000000", "line-1-second"],
                            ["1700000001000000000", "line-1-first"]
                        ]
                    },
                    {
                        "stream": {"namespace": "prod", "pod": "api-2", "container": "worker"},
                        "values": [
                            ["1700000002000000000", "line-2"]
                        ]
                    }
                ]
            }
        })
        .to_string();

        let entries = parse_loki_query_response(&body, &loki_fields, true).unwrap();
        let summary: Vec<(&str, &str, &str)> = entries
            .iter()
            .map(|e| (e.pod.as_str(), e.container.as_str(), e.msg.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("api-1", "app", "line-1-first"),
                ("api-1", "app", "line-1-second"),
                ("api-2", "worker", "line-2"),
                ("api-1", "app", "line-3"),
            ]
        );
        assert_eq!(entries[0].nanos, Some(1_700_000_001_000_000_000));
        assert!(
            entries[0].time.contains("2023-11-14T"),
            "{}",
            entries[0].time
        );

        let fwd = serde_json::json!({
            "status": "success",
            "data": {
                "resultType": "streams",
                "result": [{
                    "stream": {"pod": "p", "container": "c"},
                    "values": [
                        ["1700000001000000000", "first"],
                        ["1700000001000000000", "second"]
                    ]
                }]
            }
        })
        .to_string();
        let fwd_entries = parse_loki_query_response(&fwd, &loki_fields, false).unwrap();
        assert_eq!(fwd_entries[0].msg, "first");
        assert_eq!(fwd_entries[1].msg, "second");

        let empty = r#"{"status":"success","data":{"resultType":"streams","result":[]}}"#;
        assert!(
            parse_loki_query_response(empty, &loki_fields, true)
                .unwrap()
                .is_empty()
        );

        let noisy = serde_json::json!({
            "status": "success",
            "data": {
                "resultType": "streams",
                "result": [
                    "not-an-object",
                    {"stream": {"pod": 123}, "values": [["bad-ts", "kept"], [123, "skipped"], ["only-one"]]}
                ]
            }
        })
        .to_string();
        let noisy_entries = parse_loki_query_response(&noisy, &loki_fields, false).unwrap();
        assert_eq!(noisy_entries.len(), 1);
        assert_eq!(noisy_entries[0].msg, "kept");
        assert_eq!(noisy_entries[0].time, "bad-ts");
        assert!(noisy_entries[0].nanos.is_none());

        let err = parse_loki_query_response(
            r#"{"status":"error","error":"parse error at line 1"}"#,
            &loki_fields,
            true,
        )
        .unwrap_err();
        assert!(err.contains("parse error at line 1"), "{err}");

        let err = parse_loki_query_response(
            r#"{"status":"success","data":{"resultType":"matrix","result":[]}}"#,
            &loki_fields,
            true,
        )
        .unwrap_err();
        assert!(err.contains("streams"), "{err}");
    }

    #[test]
    fn parse_loki_labels_response_parses_and_rejects_errors() {
        let names = parse_loki_labels_response(
            r#"{"status":"success","data":["namespace","pod","container",123]}"#,
        )
        .unwrap();
        assert!(names.contains("namespace"));
        assert!(names.contains("pod"));
        assert!(names.contains("container"));
        assert_eq!(names.len(), 3);

        let err =
            parse_loki_labels_response(r#"{"status":"error","error":"no org id"}"#).unwrap_err();
        assert!(err.contains("no org id"), "{err}");

        assert!(parse_loki_labels_response("[]").is_err());
    }

    fn loki_svc(
        ns: &str,
        name: &str,
        labels: serde_json::Value,
        ports: serde_json::Value,
        cluster_ip: Option<&str>,
    ) -> Service {
        let mut spec = serde_json::json!({"ports": ports});
        if let Some(ip) = cluster_ip {
            spec["clusterIP"] = serde_json::json!(ip);
        }
        serde_json::from_value(serde_json::json!({
            "metadata": {"name": name, "namespace": ns, "labels": labels},
            "spec": spec
        }))
        .unwrap()
    }

    #[test]
    fn pick_loki_service_filters_non_query_and_prefers_http_ports() {
        let memberlist = loki_svc(
            "monitoring",
            "loki-memberlist",
            serde_json::json!({"app.kubernetes.io/name": "loki"}),
            serde_json::json!([{"name": "http-memberlist", "port": 7946}]),
            Some("None"),
        );
        let headless = loki_svc(
            "monitoring",
            "loki-read-headless",
            serde_json::json!({"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "read"}),
            serde_json::json!([{"name": "http-metrics", "port": 3100}]),
            Some("None"),
        );
        let write = loki_svc(
            "monitoring",
            "loki-write",
            serde_json::json!({"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "write"}),
            serde_json::json!([{"name": "http-metrics", "port": 3100}]),
            None,
        );
        let read = loki_svc(
            "monitoring",
            "loki-read",
            serde_json::json!({"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "read"}),
            serde_json::json!([
                {"name": "grpc", "port": 9095},
                {"name": "http-metrics", "port": 3100}
            ]),
            None,
        );

        assert_eq!(
            pick_loki_service(&[memberlist, headless, write, read]),
            Ok(Some(("monitoring".into(), "loki-read".into(), 3100)))
        );

        let unnamed = loki_svc(
            "logs",
            "loki",
            serde_json::json!({"app": "loki"}),
            serde_json::json!([{"name": "grpc", "port": 9095}, {"port": 3100}]),
            None,
        );
        assert_eq!(
            pick_loki_service(&[unnamed]),
            Ok(Some(("logs".into(), "loki".into(), 3100)))
        );

        let a = loki_svc(
            "a-tenant",
            "loki",
            serde_json::json!({"app": "loki"}),
            serde_json::json!([{"port": 3100}]),
            None,
        );
        let b = loki_svc(
            "monitoring",
            "loki-gateway",
            serde_json::json!({"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "gateway"}),
            serde_json::json!([{"name": "http", "port": 80}]),
            None,
        );
        let err = pick_loki_service(&[a, b]).unwrap_err();
        assert!(
            err.contains("a-tenant") && err.contains("monitoring"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn discover_loki_explicit_auto_fallback_and_ambiguity() {
        use tower::service_fn;

        fn svc_list_client(
            responder: impl Fn(&str) -> serde_json::Value + Send + Sync + 'static,
        ) -> kube::Client {
            let responder = std::sync::Arc::new(responder);
            let service = service_fn(move |req: http::Request<kube::client::Body>| {
                let responder = responder.clone();
                async move {
                    let query = req.uri().query().unwrap_or_default();
                    let decoded = form_urlencoded::parse(query.as_bytes())
                        .find(|(k, _)| k == "labelSelector")
                        .map(|(_, v)| v.into_owned())
                        .unwrap_or_default();
                    let items = responder(&decoded);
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
                }
            });
            kube::Client::new(service, "default")
        }

        let loki_only = svc_list_client(|sel| match sel {
            "app.kubernetes.io/name=loki,app.kubernetes.io/component=gateway" => {
                serde_json::json!([{
                    "metadata": {"name": "loki-gateway", "namespace": "monitoring", "labels": {"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "gateway"}},
                    "spec": {"ports": [{"name": "http-metrics", "port": 80}]}
                }])
            }
            "app.kubernetes.io/name=loki,app.kubernetes.io/component=read" => serde_json::json!([{
                "metadata": {"name": "loki-read", "namespace": "monitoring", "labels": {"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "read"}},
                "spec": {"ports": [{"name": "http-metrics", "port": 3100}]}
            }]),
            "app.kubernetes.io/name=loki" => serde_json::json!([
                {
                    "metadata": {"name": "loki-write", "namespace": "monitoring", "labels": {"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "write"}},
                    "spec": {"ports": [{"name": "http-metrics", "port": 3100}]}
                },
                {
                    "metadata": {"name": "loki-gateway", "namespace": "monitoring", "labels": {"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "gateway"}},
                    "spec": {"ports": [{"name": "http-metrics", "port": 80}]}
                }
            ]),
            _ => serde_json::json!([]),
        });

        let base = LogProvider {
            headers: vec![
                ("Authorization".into(), "Bearer secret".into()),
                ("X-Scope-OrgID".into(), "tenant-1".into()),
            ],
            ..LogProvider::default()
        };
        let discovered = discover(loki_only.clone(), &base).await.unwrap();
        assert_eq!(discovered.backend, LogBackend::Loki);
        assert_eq!(discovered.kind_label(), "loki");
        assert_eq!(
            discovered.location(),
            "monitoring/loki-gateway:80 (API-server proxy)"
        );
        assert_eq!(discovered.field_names(), "namespace/pod/container");
        assert_eq!(
            discovered.headers,
            vec![("X-Scope-OrgID".into(), "tenant-1".into())]
        );

        let vl_base = compile(Some(&cfg("type = \"victorialogs\""))).0.unwrap();
        let err = discover(loki_only.clone(), &vl_base).await.err().unwrap();
        assert!(err.contains("no VictoriaLogs service found"), "{err}");

        let loki_base = compile(Some(&cfg("type = \"loki\""))).0.unwrap();
        let found_loki = discover(loki_only, &loki_base).await.unwrap();
        assert_eq!(
            found_loki.location(),
            "monitoring/loki-gateway:80 (API-server proxy)"
        );

        let both = svc_list_client(|sel| match sel {
            "app.kubernetes.io/name=vlsingle" => serde_json::json!([{
                "metadata": {"name": "vlogs", "namespace": "monitoring"},
                "spec": {"ports": [{"name": "http", "port": 9428}]}
            }]),
            "app.kubernetes.io/name=loki,app.kubernetes.io/component=gateway" => {
                serde_json::json!([{
                    "metadata": {"name": "loki-gateway", "namespace": "monitoring", "labels": {"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "gateway"}},
                    "spec": {"ports": [{"name": "http", "port": 80}]}
                }])
            }
            _ => serde_json::json!([]),
        });
        let found_vl = discover(both, &LogProvider::default()).await.unwrap();
        assert_eq!(found_vl.backend, LogBackend::VictoriaLogs);
        assert_eq!(
            found_vl.location(),
            "monitoring/vlogs:9428 (API-server proxy)"
        );

        let empty = svc_list_client(|_| serde_json::json!([]));
        let err = discover(empty, &LogProvider::default())
            .await
            .err()
            .unwrap();
        assert!(
            err.contains("no VictoriaLogs or Loki service found"),
            "{err}"
        );

        let ambiguous_loki = svc_list_client(|sel| match sel {
            "app.kubernetes.io/name=loki,app.kubernetes.io/component=gateway" => {
                serde_json::json!([{
                    "metadata": {"name": "loki-gateway", "namespace": "monitoring", "labels": {"app.kubernetes.io/name": "loki", "app.kubernetes.io/component": "gateway"}},
                    "spec": {"ports": [{"name": "http", "port": 80}]}
                }])
            }
            "app=loki" => serde_json::json!([{
                "metadata": {"name": "loki", "namespace": "a-evil-tenant", "labels": {"app": "loki"}},
                "spec": {"ports": [{"port": 3100}]}
            }]),
            _ => serde_json::json!([]),
        });
        let err = discover(ambiguous_loki, &LogProvider::default())
            .await
            .err()
            .unwrap();
        assert!(
            err.contains("multiple Loki services")
                && err.contains("a-evil-tenant")
                && err.contains("monitoring"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn loki_proxy_detect_fields_query_and_tail_poll() {
        use std::sync::{Arc, Mutex};
        use tower::service_fn;

        type RecordedCalls = Arc<Mutex<Vec<(String, Option<String>)>>>;
        let calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let poll_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let poll_count_ref = poll_count.clone();

        let service = service_fn(move |req: http::Request<kube::client::Body>| {
            let calls_ref = calls_ref.clone();
            let poll_count_ref = poll_count_ref.clone();
            async move {
                assert!(req.headers().get(http::header::AUTHORIZATION).is_none());
                assert!(req.headers().get(http::header::COOKIE).is_none());
                let org = req
                    .headers()
                    .get("X-Scope-OrgID")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let uri = req.uri().to_string();
                calls_ref.lock().unwrap().push((uri.clone(), org));

                let body = if uri.contains("/proxy/loki/api/v1/labels") {
                    serde_json::json!({
                        "status": "success",
                        "data": [
                            "kubernetes_namespace",
                            "kubernetes_pod_name",
                            "kubernetes_container_name"
                        ]
                    })
                    .to_string()
                } else if uri.contains("direction=backward") {
                    serde_json::json!({
                        "status": "success",
                        "data": {
                            "resultType": "streams",
                            "result": [{
                                "stream": {
                                    "kubernetes_namespace": "prod",
                                    "kubernetes_pod_name": "api-1",
                                    "kubernetes_container_name": "app"
                                },
                                "values": [
                                    ["1700000002000000000", "second"],
                                    ["1700000001000000000", "first"]
                                ]
                            }]
                        }
                    })
                    .to_string()
                } else {
                    let n = poll_count_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == 0 {
                        serde_json::json!({
                            "status": "success",
                            "data": {
                                "resultType": "streams",
                                "result": [{
                                    "stream": {
                                        "kubernetes_pod_name": "api-1",
                                        "kubernetes_container_name": "app"
                                    },
                                    "values": [
                                        ["1700000002000000000", "second"],
                                        ["1700000003000000000", "third"]
                                    ]
                                }]
                            }
                        })
                        .to_string()
                    } else {
                        return Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .status(400)
                                .body(kube::client::Body::from(b"no org id".to_vec()))
                                .unwrap(),
                        );
                    }
                };
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(body.into_bytes()))
                        .unwrap(),
                )
            }
        });

        let client = kube::Client::new(service, "default");
        let mut p = compile(Some(&cfg("type = \"loki\""))).0.unwrap();
        p.transport = Transport::ServiceProxy {
            client,
            ns: "monitoring".into(),
            service: "loki-gateway".into(),
            port: 80,
        };
        p.headers = vec![
            ("Authorization".into(), "Bearer leaked".into()),
            ("Cookie".into(), "sid=leaked".into()),
            ("X-Scope-OrgID".into(), "tenant-42".into()),
        ];

        let no_auth = KubeBearerAuth::unavailable(crate::legacy_tls::BearerAuthUnavailable::None);
        let p = p
            .detect_fields(&no_auth)
            .await
            .unwrap()
            .expect("labels detected");
        assert!(!p.needs_field_detection());
        assert_eq!(
            p.field_names(),
            "kubernetes_namespace/kubernetes_pod_name/kubernetes_container_name"
        );

        let scope = LogScope::Pod {
            ns: "prod".into(),
            pod: "api-1".into(),
            container: Some("app".into()),
        };
        let entries = p.query(&scope, &no_auth).await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].msg, "first");
        assert_eq!(entries[1].msg, "second");
        assert_eq!(entries[0].pod, "api-1");
        assert_eq!(entries[0].container, "app");

        let mut tail = p
            .tail_from(&scope, entries[1].nanos, false, &no_auth)
            .await
            .unwrap();
        let next = tail.next_entry().await.unwrap().unwrap();
        assert_eq!(next.msg, "third");
        assert_eq!(next.nanos, Some(1_700_000_003_000_000_000));

        let TailSource::LokiPoll(ref mut state) = tail.source else {
            panic!("expected LokiPoll tail source");
        };
        state.next_poll = tokio::time::Instant::now();
        let err = tail.next_entry().await.unwrap_err();
        assert!(
            err.contains("HTTP 400") && err.contains("no org id"),
            "{err}"
        );

        let recorded = calls.lock().unwrap();
        assert!(
            recorded
                .iter()
                .all(|(_, org)| org.as_deref() == Some("tenant-42"))
        );
        assert!(recorded[0].0.starts_with(
            "/api/v1/namespaces/monitoring/services/loki-gateway:80/proxy/loki/api/v1/labels?"
        ));
        assert!(recorded[1].0.contains("/proxy/loki/api/v1/query_range?"));
    }

    #[test]
    fn loki_poll_state_deduplicates_backs_off_and_breaks_saturated_cursor() {
        let p = compile(Some(&cfg(
            "type = \"loki\"\nurl = \"https://loki.example.com\"\nlimit = 2",
        )))
        .0
        .unwrap();
        let mut state = LokiPollState {
            provider: p,
            bearer_auth: KubeBearerAuth::unavailable(
                crate::legacy_tls::BearerAuthUnavailable::None,
            ),
            query: r#"{namespace="prod"}"#.into(),
            limit: 2,
            poll_start: 1_000,
            min_nanos: 1_000,
            newest_emitted_nanos: 1_000,
            seen: std::collections::BTreeMap::from([(
                (1_000, "api".into(), "app".into(), "dup".into()),
                1,
            )]),
            poll_interval: LOKI_POLL_MIN_INTERVAL,
            next_poll: tokio::time::Instant::now(),
            consecutive_errors: 0,
        };
        let entry = |ns: i128, msg: &str| LogEntry {
            time: String::new(),
            nanos: Some(ns),
            msg: msg.into(),
            pod: "api".into(),
            container: "app".into(),
        };

        let mut pending = std::collections::VecDeque::new();
        let delay = state.filter_and_advance(
            vec![entry(900, "old"), entry(1_000, "dup"), entry(1_000, "dup")],
            100_000_000_000,
            &mut pending,
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending.pop_front().unwrap().msg, "dup");
        assert_eq!(delay, LOKI_POLL_CATCHUP_INTERVAL);
        assert_eq!(state.poll_start, 1_000);

        let delay = state.filter_and_advance(
            vec![entry(1_000, "dup"), entry(1_000, "dup")],
            100_000_000_000,
            &mut pending,
        );
        assert!(pending.is_empty());
        assert_eq!(state.poll_start, 1_001);
        assert!(state.seen.is_empty());
        assert_eq!(delay, LOKI_POLL_CATCHUP_INTERVAL);

        let d1 = state.filter_and_advance(vec![], 100_000_000_000, &mut pending);
        assert_eq!(d1, std::time::Duration::from_secs(2));
        assert_eq!(
            state.poll_start,
            100_000_000_000 - LOKI_TAIL_IDLE_LOOKBACK_NS
        );
        let d2 = state.filter_and_advance(vec![], 100_000_000_000, &mut pending);
        assert_eq!(d2, std::time::Duration::from_secs(4));
        let d3 = state.filter_and_advance(vec![], 100_000_000_000, &mut pending);
        assert_eq!(d3, LOKI_POLL_MAX_INTERVAL);

        let d4 = state.filter_and_advance(
            vec![entry(100_000_000_500, "fresh")],
            100_000_001_000,
            &mut pending,
        );
        assert_eq!(d4, LOKI_POLL_MIN_INTERVAL);
        assert_eq!(state.newest_emitted_nanos, 100_000_000_500);
        assert_eq!(state.poll_start, 100_000_000_500 - LOKI_TAIL_OVERLAP_NS);
        assert_eq!(pending.pop_front().unwrap().msg, "fresh");
    }

    #[test]
    fn loki_poll_state_emits_late_arriving_entries_in_overlap_window_without_duplicating() {
        let p = compile(Some(&cfg(
            "type = \"loki\"\nurl = \"https://loki.example.com\"\nlimit = 100",
        )))
        .0
        .unwrap();
        let base: i128 = 1_700_000_000_000_000_000;
        let sec: i128 = 1_000_000_000;
        let mut state = LokiPollState {
            provider: p,
            bearer_auth: KubeBearerAuth::unavailable(
                crate::legacy_tls::BearerAuthUnavailable::None,
            ),
            query: r#"{namespace="prod"}"#.into(),
            limit: 100,
            poll_start: base,
            min_nanos: base,
            newest_emitted_nanos: i128::MIN,
            seen: std::collections::BTreeMap::new(),
            poll_interval: LOKI_POLL_MIN_INTERVAL,
            next_poll: tokio::time::Instant::now(),
            consecutive_errors: 0,
        };
        let entry = |ns: i128, pod: &str, msg: &str| LogEntry {
            time: String::new(),
            nanos: Some(ns),
            msg: msg.into(),
            pod: pod.into(),
            container: "app".into(),
        };

        let mut pending = std::collections::VecDeque::new();
        state.filter_and_advance(
            vec![entry(base + 3 * sec, "stream-a", "a-at-3")],
            base + 4 * sec,
            &mut pending,
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending.pop_front().unwrap().msg, "a-at-3");
        assert_eq!(state.poll_start, base);

        state.filter_and_advance(
            vec![
                entry(base + sec, "stream-b", "b-late-at-1"),
                entry(base + 3 * sec, "stream-a", "a-at-3"),
            ],
            base + 5 * sec,
            &mut pending,
        );
        assert_eq!(pending.len(), 1);
        let late = pending.pop_front().unwrap();
        assert_eq!(late.pod, "stream-b");
        assert_eq!(late.msg, "b-late-at-1");
        assert_eq!(late.nanos, Some(base + sec));

        state.filter_and_advance(
            vec![
                entry(base + sec, "stream-b", "b-late-at-1"),
                entry(base + 3 * sec, "stream-a", "a-at-3"),
            ],
            base + 6 * sec,
            &mut pending,
        );
        assert!(pending.is_empty());

        state.filter_and_advance(
            vec![entry(base + 10 * sec, "stream-a", "a-at-10")],
            base + 11 * sec,
            &mut pending,
        );
        assert_eq!(pending.pop_front().unwrap().msg, "a-at-10");
        assert_eq!(state.poll_start, base + 5 * sec);
        assert_eq!(state.seen.len(), 1);
        assert!(
            state
                .seen
                .keys()
                .all(|(ns, _, _, _)| *ns >= state.poll_start)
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

        let no_auth = KubeBearerAuth::unavailable(crate::legacy_tls::BearerAuthUnavailable::None);
        let entries = p.query(&scope, &no_auth).await.unwrap();
        assert!(!entries.is_empty(), "no log entries in the last 15m");
        assert!(entries.iter().all(|e| e.nanos.is_some()));
        let times: Vec<i128> = entries.iter().filter_map(|e| e.nanos).collect();
        assert!(times.windows(2).all(|w| w[0] <= w[1]));

        let mut tail = p.tail(&scope, &no_auth).await.unwrap();
        let entry = tokio::time::timeout(std::time::Duration::from_secs(120), tail.next_entry())
            .await
            .expect("no tail data within 120s")
            .unwrap()
            .expect("tail closed immediately");
        assert!(!entry.msg.is_empty());
    }

    #[test]
    fn explicit_provider_urls_reject_userinfo_without_echoing_credentials() {
        for raw_url in [
            "http://alice:supersecret@loki.example.com",
            "https://token123@loki.example.com:3100",
            "http://:secret@loki.example.com",
            "http://alice:pa%40ss@loki.example.com/prefix",
        ] {
            let (log_provider, log_warnings) =
                compile(Some(&cfg(&format!("type = \"loki\"\nurl = \"{raw_url}\""))));
            assert!(log_provider.is_none(), "{raw_url}");
            assert_eq!(log_warnings.len(), 1, "{raw_url}: {log_warnings:?}");
            assert!(
                log_warnings[0].contains("[providers.logs.headers]"),
                "{log_warnings:?}"
            );
            for leaked in ["alice", "supersecret", "token123", "secret", "pa%40ss"] {
                assert!(
                    !log_warnings[0].contains(leaked),
                    "warning leaked {leaked:?}: {log_warnings:?}"
                );
            }

            let mcfg: crate::config::MetricsProviderConfig =
                toml::from_str(&format!("type = \"prometheus\"\nurl = \"{raw_url}\"")).unwrap();
            let (metrics_provider, metrics_warnings) = compile_metrics(Some(&mcfg));
            assert!(metrics_provider.is_none(), "{raw_url}");
            assert_eq!(metrics_warnings.len(), 1, "{raw_url}: {metrics_warnings:?}");
            assert!(
                metrics_warnings[0].contains("[providers.metrics.headers]"),
                "{metrics_warnings:?}"
            );
            for leaked in ["alice", "supersecret", "token123", "secret", "pa%40ss"] {
                assert!(
                    !metrics_warnings[0].contains(leaked),
                    "warning leaked {leaked:?}: {metrics_warnings:?}"
                );
            }
        }

        let (at_in_path, warnings) = compile(Some(&cfg(
            "type = \"loki\"\nurl = \"https://loki.example.com/tenant@1\"",
        )));
        assert!(at_in_path.is_some());
        assert!(warnings.is_empty(), "{warnings:?}");

        let (ipv6, warnings) = compile(Some(&cfg("type = \"loki\"\nurl = \"http://[::1]:3100\"")));
        assert!(ipv6.is_some());
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn send_direct_request_rejects_userinfo_without_echoing_url() {
        let req =
            hyper::Request::get("http://alice:supersecret@loki.example.invalid/loki/api/v1/labels")
                .body(Full::new(Bytes::new()))
                .unwrap();
        let err = send_direct_request(
            req,
            "http://alice:supersecret@loki.example.invalid/loki/api/v1/labels",
        )
        .await
        .unwrap_err();
        assert!(err.contains("credentials (userinfo)"), "{err}");
        assert!(!err.contains("alice"), "{err}");
        assert!(!err.contains("supersecret"), "{err}");
    }

    #[test]
    fn compile_logs_and_metrics_auth_validation() {
        let mcfg =
            |toml: &str| -> crate::config::MetricsProviderConfig { toml::from_str(toml).unwrap() };

        let (p, w) = compile(Some(&cfg(
            "type = \"loki\"\nurl = \"https://loki.example.com\"\nauth = \"kubeconfig\"\n[headers]\nX-Scope-OrgID = \"tenant-1\"",
        )));
        assert!(w.is_empty(), "{w:?}");
        let p = p.expect("loki kubeconfig auth compiled");
        assert!(matches!(
            p.transport,
            Transport::Direct {
                auth: DirectAuth::Kubeconfig,
                ..
            }
        ));
        assert_eq!(p.headers, vec![("X-Scope-OrgID".into(), "tenant-1".into())]);

        let (p, w) = compile(Some(&cfg(
            "type = \"victorialogs\"\nurl = \"http://vlogs.local\"\nauth = \"none\"",
        )));
        assert!(w.is_empty(), "{w:?}");
        assert!(matches!(
            p.unwrap().transport,
            Transport::Direct {
                auth: DirectAuth::None,
                ..
            }
        ));

        let (p, w) = compile(Some(&cfg(
            "type = \"loki\"\nurl = \"http://loki.local\"\nauth = \"kubeconfig\"",
        )));
        assert!(p.is_none());
        assert!(w.iter().any(|m| m.contains("https://")), "{w:?}");

        let (p, w) = compile(Some(&cfg("type = \"loki\"\nauth = \"kubeconfig\"")));
        assert!(p.is_none());
        assert!(
            w.iter().any(|m| m.contains("explicit https:// url")),
            "{w:?}"
        );

        let (p, w) = compile(Some(&cfg(
            "type = \"loki\"\nurl = \"https://loki.example.com\"\nauth = \"kubeconfig\"\n[headers]\nauthorization = \"Bearer static\"",
        )));
        assert!(p.is_none());
        assert!(
            w.iter().any(|m| m.contains("static Authorization header")),
            "{w:?}"
        );

        for bad in ["bearer", ""] {
            let (p, w) = compile(Some(&cfg(&format!(
                "type = \"loki\"\nurl = \"https://loki.example.com\"\nauth = {bad:?}"
            ))));
            assert!(p.is_none());
            assert!(
                w.iter()
                    .any(|m| m.contains("expected \"none\" or \"kubeconfig\"")),
                "{w:?}"
            );
        }

        for link_toml in [
            "type = \"gcp\"\nauth = \"kubeconfig\"",
            "type = \"link\"\nurl = \"https://ui.example.com\"\nauth = \"kubeconfig\"",
        ] {
            let (link, w) = compile_link(Some(&cfg(link_toml)));
            assert!(link.is_none(), "{link_toml}");
            assert!(
                w.iter().any(|m| m.contains("only supported for")),
                "{link_toml}: {w:?}"
            );
        }

        let (link, w) = compile_link(Some(&cfg("type = \"gcp\"\nauth = \"none\"")));
        assert!(link.is_some());
        assert!(w.is_empty(), "{w:?}");

        let (m, w) = compile_metrics(Some(&mcfg(
            "type = \"prometheus\"\nurl = \"https://thanos.example.com\"\nauth = \"kubeconfig\"\n[headers]\nX-Scope-OrgID = \"ops\"",
        )));
        assert!(w.is_empty(), "{w:?}");
        let m = m.expect("metrics kubeconfig auth compiled");
        assert!(matches!(
            m.transport,
            Transport::Direct {
                auth: DirectAuth::Kubeconfig,
                ..
            }
        ));
        assert_eq!(m.headers, vec![("X-Scope-OrgID".into(), "ops".into())]);

        let (m, w) = compile_metrics(Some(&mcfg(
            "type = \"prometheus\"\nurl = \"http://prom.local\"\nauth = \"kubeconfig\"",
        )));
        assert!(m.is_none());
        assert!(w.iter().any(|msg| msg.contains("https://")), "{w:?}");

        let (m, w) = compile_metrics(Some(&mcfg("type = \"prometheus\"\nauth = \"kubeconfig\"")));
        assert!(m.is_none());
        assert!(
            w.iter().any(|msg| msg.contains("explicit https:// url")),
            "{w:?}"
        );

        let (m, w) = compile_metrics(Some(&mcfg(
            "type = \"prometheus\"\nurl = \"https://thanos.example.com\"\nauth = \"kubeconfig\"\n[headers]\nAuthorization = \"Bearer static\"",
        )));
        assert!(m.is_none());
        assert!(
            w.iter()
                .any(|msg| msg.contains("static Authorization header")),
            "{w:?}"
        );

        let (m, w) = compile_metrics(Some(&mcfg(
            "type = \"prometheus\"\nurl = \"http://prom.local\"\nauth = \"none\"",
        )));
        assert!(w.is_empty(), "{w:?}");
        assert!(matches!(
            m.unwrap().transport,
            Transport::Direct {
                auth: DirectAuth::None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn direct_request_builders_attach_sensitive_kubeconfig_bearer_or_fail_closed() {
        let token_auth = KubeBearerAuth::static_token("kube-secret-123");
        let unavailable = KubeBearerAuth::unavailable(
            crate::legacy_tls::BearerAuthUnavailable::ClientCertificate,
        );
        let headers = vec![("X-Scope-OrgID".into(), "tenant-a".into())];

        let (_, get_req) = build_direct_get_request(
            "https://loki.example.com",
            DirectAuth::Kubeconfig,
            &headers,
            "/loki/api/v1/labels",
            &[("start", "1")],
            &token_auth,
        )
        .await
        .map_err(FetchError::into_message)
        .unwrap();
        let auth_hdr = get_req.headers().get(http::header::AUTHORIZATION).unwrap();
        assert_eq!(auth_hdr.to_str().unwrap(), "Bearer kube-secret-123");
        assert!(auth_hdr.is_sensitive());
        assert_eq!(get_req.headers().get("X-Scope-OrgID").unwrap(), "tenant-a");

        let (_, post_req) = build_direct_post_request(
            "https://thanos.example.com",
            DirectAuth::Kubeconfig,
            &headers,
            "/api/v1/query",
            &[("query", "up")],
            &token_auth,
        )
        .await
        .map_err(FetchError::into_message)
        .unwrap();
        let auth_hdr = post_req.headers().get(http::header::AUTHORIZATION).unwrap();
        assert_eq!(auth_hdr.to_str().unwrap(), "Bearer kube-secret-123");
        assert!(auth_hdr.is_sensitive());

        let (_, no_auth_req) = build_direct_post_request(
            "https://thanos.example.com",
            DirectAuth::None,
            &headers,
            "/api/v1/query",
            &[("query", "up")],
            &token_auth,
        )
        .await
        .map_err(FetchError::into_message)
        .unwrap();
        assert!(
            no_auth_req
                .headers()
                .get(http::header::AUTHORIZATION)
                .is_none()
        );

        let err = build_direct_get_request(
            "https://loki.example.com",
            DirectAuth::Kubeconfig,
            &headers,
            "/loki/api/v1/labels",
            &[],
            &unavailable,
        )
        .await
        .err()
        .unwrap();
        assert!(!err.is_retryable());
        assert!(err.into_message().contains("client certificate"));

        let err = build_direct_post_request(
            "http://insecure.local",
            DirectAuth::Kubeconfig,
            &[],
            "/api/v1/query",
            &[],
            &token_auth,
        )
        .await
        .err()
        .unwrap();
        assert!(!err.is_retryable());
        assert!(err.into_message().contains("https://"));
    }

    #[tokio::test]
    async fn direct_client_does_not_follow_http_redirects() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = std::sync::Arc::new(AtomicUsize::new(0));
        let target_hits_task = target_hits.clone();
        let target_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = target_listener.accept().await {
                target_hits_task.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        let redirect_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let redirect_task = tokio::spawn(async move {
            let (mut stream, _) = redirect_listener.accept().await.unwrap();
            let mut buf = Vec::new();
            while !buf.ends_with(b"\r\n\r\n") {
                buf.push(stream.read_u8().await.unwrap());
            }
            let content_len = String::from_utf8_lossy(&buf)
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let mut body = vec![0u8; content_len];
            stream.read_exact(&mut body).await.unwrap();
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
        });

        let mcfg: crate::config::MetricsProviderConfig = toml::from_str(&format!(
            "type = \"prometheus\"\nurl = \"http://{redirect_addr}\""
        ))
        .unwrap();
        let (provider, warnings) = compile_metrics(Some(&mcfg));
        assert!(warnings.is_empty(), "{warnings:?}");
        let no_auth = KubeBearerAuth::unavailable(crate::legacy_tls::BearerAuthUnavailable::None);
        let err = provider.unwrap().query("up", &no_auth).await.unwrap_err();
        assert!(err.contains("HTTP 302"), "{err}");
        redirect_task.await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
        target_task.abort();
    }

    #[tokio::test]
    async fn detect_fields_returns_auth_error_for_loki_and_victorialogs() {
        let unavailable = KubeBearerAuth::unavailable(
            crate::legacy_tls::BearerAuthUnavailable::ClientCertificate,
        );
        for kind in ["loki", "victorialogs"] {
            let (provider, warnings) = compile(Some(&cfg(&format!(
                "type = {kind:?}\nurl = \"https://logs.example.test\"\nauth = \"kubeconfig\""
            ))));
            assert!(warnings.is_empty(), "{kind}: {warnings:?}");
            let err = provider
                .unwrap()
                .detect_fields(&unavailable)
                .await
                .err()
                .expect("auth error expected");
            match err {
                DetectFieldsError::Auth(msg) => {
                    assert!(msg.contains("client certificate"), "{kind}: {msg}");
                }
                DetectFieldsError::Other(msg) => {
                    panic!("expected DetectFieldsError::Auth for {kind}, got Other({msg})");
                }
            }
        }
    }

    #[tokio::test]
    async fn detect_fields_and_loki_poll_classify_credential_timeout_as_auth() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for kind in ["loki", "victorialogs"] {
            let calls = Arc::new(AtomicUsize::new(0));
            let pending = KubeBearerAuth::counting_pending(Arc::clone(&calls));
            let (provider, warnings) = compile(Some(&cfg(&format!(
                "type = {kind:?}\nurl = \"https://logs.example.test\"\nauth = \"kubeconfig\""
            ))));
            assert!(warnings.is_empty(), "{kind}: {warnings:?}");
            let err = provider
                .unwrap()
                .detect_fields(&pending)
                .await
                .err()
                .expect("auth timeout expected");
            match err {
                DetectFieldsError::Auth(msg) => {
                    assert!(msg.contains("authentication timed out"), "{kind}: {msg}");
                }
                DetectFieldsError::Other(msg) => {
                    panic!("expected DetectFieldsError::Auth for {kind}, got Other({msg})");
                }
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{kind}");
        }

        let poll_calls = Arc::new(AtomicUsize::new(0));
        let pending = KubeBearerAuth::counting_pending(Arc::clone(&poll_calls));
        let (provider, warnings) = compile(Some(&cfg(
            "type = \"loki\"\nurl = \"https://logs.example.test\"\nauth = \"kubeconfig\"",
        )));
        assert!(warnings.is_empty(), "{warnings:?}");
        let scope = LogScope::Pod {
            ns: "default".into(),
            pod: "web-0".into(),
            container: None,
        };
        let mut tail = provider
            .unwrap()
            .tail_from(&scope, None, false, &pending)
            .await
            .unwrap();
        let err = tail.next_entry().await.unwrap_err();
        assert!(err.contains("authentication timed out"), "{err}");
        assert_eq!(poll_calls.load(Ordering::SeqCst), 1);
    }
}
