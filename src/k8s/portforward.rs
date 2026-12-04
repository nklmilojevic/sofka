//! Native Kubernetes port-forwarding over `kube-rs` WebSockets with automatic
//! target re-resolution and reconnect.
//!
//! Each forward owns one or more local TCP listeners (kept bound across
//! reconnects and recoverable API errors until the forward is explicitly
//! stopped or dropped, so callers never lose their local port during a
//! rollout or credential refresh) and a supervisor task that:
//! - resolves Pods, Services (via `EndpointSlice`, `Endpoints`, or selector),
//!   and workloads (`Deployment`, `StatefulSet`, `DaemonSet`, `ReplicaSet`),
//!   including `Service.spec.ports[].targetPort` and named container ports;
//! - opens a `kube::Api::<Pod>::portforward` stream per accepted TCP
//!   connection and proxies bytes bidirectionally;
//! - detects pod restarts, deletions, and stream failures, re-resolving a
//!   healthy Ready backing pod with bounded exponential backoff;
//! - cancels cleanly via a shutdown channel on `:pf` stop, context switch,
//!   suspend/resume, or app exit.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::core::v1::{Endpoints, Pod, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::Client;
use kube::api::{Api, ListParams};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

/// Maximum concurrent proxied TCP connections per port-forward.
const MAX_CONCURRENT_CONNECTIONS: usize = 128;

/// Grace period to await `Portforwarder::join` after a TCP connection closes
/// cleanly before aborting the WebSocket driver.
const UPSTREAM_JOIN_GRACE: Duration = Duration::from_secs(2);

/// Pause after a transient `accept` error (e.g. `EMFILE`) to avoid a tight loop.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(50);

/// Maximum character length kept for diagnostic error/reconnect reasons.
const MAX_REASON_CHARS: usize = 160;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Combined async I/O trait for upstream port-forward streams (backed by
/// `tokio::io::DuplexStream` in production and tests).
pub trait AsyncIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncIo for T {}

/// Target resource for a port-forward (`pod/name`, `svc/name`, `deploy/name`, …).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardTarget {
    Pod(String),
    Service(String),
    Deployment(String),
    StatefulSet(String),
    DaemonSet(String),
    ReplicaSet(String),
}

impl ForwardTarget {
    /// Parse a target in kubectl spelling (`pod/web`, `svc/api`, `deploy/api`,
    /// or a bare pod name `web`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(format!("invalid port-forward target '{raw}'"));
        }
        let Some((kind, name)) = trimmed.split_once('/') else {
            return Ok(Self::Pod(trimmed.to_string()));
        };
        if name.is_empty() || name.contains('/') {
            return Err(format!("invalid port-forward target '{raw}'"));
        }
        match kind.to_ascii_lowercase().as_str() {
            "pod" | "pods" | "po" => Ok(Self::Pod(name.to_string())),
            "svc" | "service" | "services" => Ok(Self::Service(name.to_string())),
            "deploy" | "deployment" | "deployments" => Ok(Self::Deployment(name.to_string())),
            "sts" | "statefulset" | "statefulsets" => Ok(Self::StatefulSet(name.to_string())),
            "ds" | "daemonset" | "daemonsets" => Ok(Self::DaemonSet(name.to_string())),
            "rs" | "replicaset" | "replicasets" => Ok(Self::ReplicaSet(name.to_string())),
            _ => Err(format!("unsupported port-forward target kind '{kind}'")),
        }
    }

    pub fn is_direct_pod(&self) -> bool {
        matches!(self, Self::Pod(_))
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Pod(n) => format!("pod/{n}"),
            Self::Service(n) => format!("svc/{n}"),
            Self::Deployment(n) => format!("deploy/{n}"),
            Self::StatefulSet(n) => format!("sts/{n}"),
            Self::DaemonSet(n) => format!("ds/{n}"),
            Self::ReplicaSet(n) => format!("rs/{n}"),
        }
    }
}

/// Remote port specification: either a numeric port (1..=65535) or an
/// IANA service port name resolved against the Service / Pod manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemotePort {
    Number(u16),
    Name(String),
}

impl RemotePort {
    /// Parse a numeric port (`1..=65535`) or IANA_SVC_NAME port name.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if let Ok(port) = raw.parse::<u16>() {
            if port == 0 {
                return Err("remote port must be from 1 to 65535".into());
            }
            return Ok(Self::Number(port));
        }
        let valid_name = (1..=15).contains(&raw.len())
            && raw
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && raw.bytes().any(|b| b.is_ascii_lowercase())
            && !raw.starts_with('-')
            && !raw.ends_with('-')
            && !raw.contains("--");
        if valid_name {
            Ok(Self::Name(raw.to_string()))
        } else {
            Err(format!("invalid remote port '{raw}'"))
        }
    }
}

/// Parsed `LOCAL:REMOTE`, `:REMOTE`, or bare `PORT` mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortSpec {
    /// Local port to bind; `0` requests an OS-assigned ephemeral port.
    pub local_port: u16,
    pub remote_port: RemotePort,
}

impl PortSpec {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty port mapping".into());
        }
        if let Some((local_s, remote_s)) = trimmed.split_once(':') {
            if remote_s.contains(':') {
                return Err(format!("invalid port mapping '{raw}'"));
            }
            let local_port = if local_s.is_empty() {
                0
            } else {
                local_s
                    .parse::<u16>()
                    .map_err(|_| format!("invalid local port '{local_s}'"))?
            };
            let remote_port = RemotePort::parse(remote_s)?;
            Ok(Self {
                local_port,
                remote_port,
            })
        } else {
            let port = trimmed
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| format!("invalid port mapping '{raw}'"))?;
            Ok(Self {
                local_port: port,
                remote_port: RemotePort::Number(port),
            })
        }
    }
}

/// Concrete Pod and container TCP port resolved for a forward target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEndpoint {
    pub pod_name: String,
    pub pod_uid: Option<String>,
    pub container_port: u16,
}

/// Live lifecycle state of a native port-forward.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardState {
    Connecting,
    Active { pod: String, remote_port: u16 },
    Reconnecting { attempt: u32, reason: String },
    Error(String),
}

impl ForwardState {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Active { .. })
    }

    pub fn is_reconnecting(&self) -> bool {
        matches!(self, Self::Connecting | Self::Reconnecting { .. })
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error(_))
    }
}

/// Error returned when resolving a target to a Ready backing pod + port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// Transient condition (rollout in progress, pod restarting, NotFound,
    /// network hiccup); supervisor will retry with bounded exponential backoff.
    Retryable(String),
    /// Non-recoverable condition (RBAC 403 Forbidden, invalid port on Service
    /// or Pod, unsupported Service type); supervisor stops trying and surfaces
    /// `ForwardState::Error`.
    Fatal(String),
}

impl ResolveError {
    pub fn message(&self) -> &str {
        match self {
            Self::Retryable(m) | Self::Fatal(m) => m,
        }
    }
}

/// Loopback bind policy for local listeners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindMode {
    /// Bind `127.0.0.1` and `[::1]` when available (succeeds if at least one
    /// loopback family binds), matching `kubectl port-forward`.
    Loopback,
    /// Bind `127.0.0.1` only (used by managed plugin forwards).
    Ipv4Only,
}

/// Configurable intervals for the reconnect supervisor (shortened in tests).
#[derive(Debug, Clone, Copy)]
pub struct ForwardTiming {
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub health_interval: Duration,
    pub connect_grace: Duration,
}

impl Default for ForwardTiming {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(15),
            health_interval: Duration::from_secs(5),
            connect_grace: Duration::from_secs(5),
        }
    }
}

/// Owns the underlying `kube::api::Portforwarder` driver so dropping a
/// cancelled connection immediately aborts its WebSocket task.
pub struct UpstreamDriver(Option<kube::api::Portforwarder>);

impl UpstreamDriver {
    pub fn kube(pf: kube::api::Portforwarder) -> Self {
        Self(Some(pf))
    }

    pub fn none() -> Self {
        Self(None)
    }

    pub fn take_kube(&mut self) -> Option<kube::api::Portforwarder> {
        self.0.take()
    }
}

impl Drop for UpstreamDriver {
    fn drop(&mut self) {
        if let Some(pf) = self.0.take() {
            pf.abort();
        }
    }
}

/// One opened upstream tunnel stream for a single accepted TCP connection.
pub struct UpstreamStream {
    pub io: Box<dyn AsyncIo>,
    /// Resolves with a pod-side error message if the server reports one on the
    /// port's error channel.
    pub error: Option<oneshot::Receiver<String>>,
    pub driver: UpstreamDriver,
}

impl UpstreamStream {
    pub fn from_io(io: impl AsyncIo + 'static) -> Self {
        Self {
            io: Box::new(io),
            error: None,
            driver: UpstreamDriver::none(),
        }
    }

    pub fn from_io_with_error(
        io: impl AsyncIo + 'static,
        error: oneshot::Receiver<String>,
    ) -> Self {
        Self {
            io: Box::new(io),
            error: Some(error),
            driver: UpstreamDriver::none(),
        }
    }
}

/// Backend abstraction for Kubernetes resolution and WebSocket stream opening,
/// allowing deterministic unit tests without a live cluster.
pub trait PortForwardBackend: Send + Sync + 'static {
    fn resolve<'a>(
        &'a self,
        namespace: &'a str,
        target: &'a ForwardTarget,
        remote: &'a RemotePort,
        avoid_pod: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ResolvedEndpoint, ResolveError>>;

    fn open_stream<'a>(
        &'a self,
        namespace: &'a str,
        pod: &'a str,
        port: u16,
    ) -> BoxFuture<'a, Result<UpstreamStream, String>>;

    fn check_pod_ready<'a>(
        &'a self,
        namespace: &'a str,
        pod: &'a str,
        expected_uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<bool, ResolveError>>;
}

/// Source of `kube::Client` for [`KubeBackend`]: either static or dynamically
/// updated when exec auth credentials renew.
enum ClientSource {
    Static(Client),
    Watch(watch::Receiver<Client>),
}

impl ClientSource {
    fn current(&self) -> Client {
        match self {
            Self::Static(c) => c.clone(),
            Self::Watch(rx) => rx.borrow().clone(),
        }
    }
}

/// Production [`PortForwardBackend`] backed by `kube::Client` and
/// `Api::<Pod>::portforward`.
pub struct KubeBackend {
    client: ClientSource,
}

impl KubeBackend {
    pub fn from_client(client: Client) -> Self {
        Self {
            client: ClientSource::Static(client),
        }
    }

    pub fn from_watch(client: watch::Receiver<Client>) -> Self {
        Self {
            client: ClientSource::Watch(client),
        }
    }

    fn client(&self) -> Client {
        self.client.current()
    }
}

impl PortForwardBackend for KubeBackend {
    fn resolve<'a>(
        &'a self,
        namespace: &'a str,
        target: &'a ForwardTarget,
        remote: &'a RemotePort,
        avoid_pod: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ResolvedEndpoint, ResolveError>> {
        Box::pin(async move {
            let client = self.client();
            match target {
                ForwardTarget::Pod(name) => {
                    resolve_pod_target(&client, namespace, name, remote).await
                }
                ForwardTarget::Service(name) => {
                    resolve_service_target(&client, namespace, name, remote, avoid_pod).await
                }
                ForwardTarget::Deployment(name) => {
                    let api: Api<Deployment> = Api::namespaced(client.clone(), namespace);
                    let dep = api
                        .get_opt(name)
                        .await
                        .map_err(|e| classify_kube_error("deployment", name, &e))?
                        .ok_or_else(|| {
                            ResolveError::Retryable(format!("deployment '{name}' not found"))
                        })?;
                    resolve_workload_target(
                        &client,
                        namespace,
                        &target.display_label(),
                        &dep.spec.selector,
                        remote,
                        avoid_pod,
                    )
                    .await
                }
                ForwardTarget::StatefulSet(name) => {
                    let api: Api<StatefulSet> = Api::namespaced(client.clone(), namespace);
                    let sts = api
                        .get_opt(name)
                        .await
                        .map_err(|e| classify_kube_error("statefulset", name, &e))?
                        .ok_or_else(|| {
                            ResolveError::Retryable(format!("statefulset '{name}' not found"))
                        })?;
                    resolve_workload_target(
                        &client,
                        namespace,
                        &target.display_label(),
                        &sts.spec.selector,
                        remote,
                        avoid_pod,
                    )
                    .await
                }
                ForwardTarget::DaemonSet(name) => {
                    let api: Api<DaemonSet> = Api::namespaced(client.clone(), namespace);
                    let ds = api
                        .get_opt(name)
                        .await
                        .map_err(|e| classify_kube_error("daemonset", name, &e))?
                        .ok_or_else(|| {
                            ResolveError::Retryable(format!("daemonset '{name}' not found"))
                        })?;
                    resolve_workload_target(
                        &client,
                        namespace,
                        &target.display_label(),
                        &ds.spec.selector,
                        remote,
                        avoid_pod,
                    )
                    .await
                }
                ForwardTarget::ReplicaSet(name) => {
                    let api: Api<ReplicaSet> = Api::namespaced(client.clone(), namespace);
                    let rs = api
                        .get_opt(name)
                        .await
                        .map_err(|e| classify_kube_error("replicaset", name, &e))?
                        .ok_or_else(|| {
                            ResolveError::Retryable(format!("replicaset '{name}' not found"))
                        })?;
                    resolve_workload_target(
                        &client,
                        namespace,
                        &target.display_label(),
                        &rs.spec.selector,
                        remote,
                        avoid_pod,
                    )
                    .await
                }
            }
        })
    }

    fn open_stream<'a>(
        &'a self,
        namespace: &'a str,
        pod: &'a str,
        port: u16,
    ) -> BoxFuture<'a, Result<UpstreamStream, String>> {
        Box::pin(async move {
            let pods: Api<Pod> = Api::namespaced(self.client(), namespace);
            let mut pf = pods
                .portforward(pod, &[port])
                .await
                .map_err(|e| sanitize_reason(&e.to_string()))?;
            let io = pf
                .take_stream(port)
                .ok_or_else(|| format!("missing port-forward stream for port {port}"))?;
            let error = pf.take_error(port).map(|fut| {
                let (tx, rx) = oneshot::channel();
                tokio::spawn(async move {
                    if let Some(msg) = fut.await
                        && !msg.is_empty()
                    {
                        let _ = tx.send(sanitize_reason(&msg));
                    }
                });
                rx
            });
            Ok(UpstreamStream {
                io: Box::new(io),
                error,
                driver: UpstreamDriver::kube(pf),
            })
        })
    }

    fn check_pod_ready<'a>(
        &'a self,
        namespace: &'a str,
        pod: &'a str,
        expected_uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<bool, ResolveError>> {
        Box::pin(async move {
            let pods: Api<Pod> = Api::namespaced(self.client(), namespace);
            let found = pods
                .get_opt(pod)
                .await
                .map_err(|e| classify_kube_error("pod", pod, &e))?;
            let Some(p) = found else {
                return Ok(false);
            };
            if expected_uid.is_some() && p.metadata.uid.as_deref() != expected_uid {
                return Ok(false);
            }
            Ok(pod_is_ready(&p))
        })
    }
}

fn classify_kube_error(kind: &str, name: &str, error: &kube::Error) -> ResolveError {
    let msg = sanitize_reason(&format!("{kind} '{name}': {error}"));
    match error {
        kube::Error::Api(status) if status.is_forbidden() => ResolveError::Fatal(msg),
        _ => ResolveError::Retryable(msg),
    }
}

async fn resolve_pod_target(
    client: &Client,
    namespace: &str,
    pod_name: &str,
    remote: &RemotePort,
) -> Result<ResolvedEndpoint, ResolveError> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let pod = pods
        .get_opt(pod_name)
        .await
        .map_err(|e| classify_kube_error("pod", pod_name, &e))?
        .ok_or_else(|| ResolveError::Retryable(format!("pod '{pod_name}' not found")))?;
    if !pod_is_ready(&pod) {
        let phase = pod
            .status
            .as_ref()
            .and_then(|s| s.phase.as_deref())
            .unwrap_or("Unknown");
        let reason = if pod.metadata.deletion_timestamp.is_some() {
            format!("pod '{pod_name}' is terminating")
        } else {
            format!("pod '{pod_name}' is not ready ({phase})")
        };
        return Err(ResolveError::Retryable(reason));
    }
    let container_port = resolve_pod_port(&pod, remote).map_err(ResolveError::Fatal)?;
    Ok(ResolvedEndpoint {
        pod_name: pod_name.to_string(),
        pod_uid: pod.metadata.uid.clone(),
        container_port,
    })
}

async fn resolve_service_target(
    client: &Client,
    namespace: &str,
    svc_name: &str,
    remote: &RemotePort,
    avoid_pod: Option<&str>,
) -> Result<ResolvedEndpoint, ResolveError> {
    let svcs: Api<Service> = Api::namespaced(client.clone(), namespace);
    let svc = svcs
        .get_opt(svc_name)
        .await
        .map_err(|e| classify_kube_error("service", svc_name, &e))?
        .ok_or_else(|| ResolveError::Retryable(format!("service '{svc_name}' not found")))?;

    if svc
        .spec
        .as_ref()
        .and_then(|s| s.type_.as_deref())
        .is_some_and(|t| t == "ExternalName")
    {
        return Err(ResolveError::Fatal(format!(
            "service '{svc_name}' is ExternalName and has no pods"
        )));
    }

    let target_port = resolve_service_port(&svc, remote).map_err(ResolveError::Fatal)?;
    let pods_api: Api<Pod> = Api::namespaced(client.clone(), namespace);

    // 1. Prefer EndpointSlices (discovery.k8s.io/v1).
    let slices_api: Api<EndpointSlice> = Api::namespaced(client.clone(), namespace);
    let slice_params =
        ListParams::default().labels(&format!("kubernetes.io/service-name={svc_name}"));
    let mut candidate_names = match slices_api.list(&slice_params).await {
        Ok(list) => extract_endpoint_slice_pods(&list.items, namespace),
        Err(_) => Vec::new(),
    };

    // 2. Fallback to v1 Endpoints if EndpointSlices yielded no pods.
    if candidate_names.is_empty() {
        let ep_api: Api<Endpoints> = Api::namespaced(client.clone(), namespace);
        if let Ok(Some(ep)) = ep_api.get_opt(svc_name).await {
            candidate_names = extract_endpoints_pods(&ep, namespace);
        }
    }

    if !candidate_names.is_empty() {
        let ordered = order_candidate_pods(candidate_names, avoid_pod);
        let mut last_port_err: Option<String> = None;
        for pod_name in ordered {
            match pods_api.get_opt(&pod_name).await {
                Ok(Some(pod)) => {
                    if !pod_is_ready(&pod) {
                        continue;
                    }
                    match resolve_pod_port(&pod, &target_port) {
                        Ok(container_port) => {
                            return Ok(ResolvedEndpoint {
                                pod_name,
                                pod_uid: pod.metadata.uid.clone(),
                                container_port,
                            });
                        }
                        Err(e) => last_port_err = Some(e),
                    }
                }
                Ok(None) => continue,
                Err(kube::Error::Api(status)) if status.is_forbidden() => {
                    // If RBAC grants pods/portforward + endpointslices without
                    // `get pods`, a numeric targetPort can still be forwarded.
                    if let RemotePort::Number(container_port) = target_port {
                        return Ok(ResolvedEndpoint {
                            pod_name,
                            pod_uid: None,
                            container_port,
                        });
                    }
                    return Err(ResolveError::Fatal(sanitize_reason(&format!(
                        "pod '{pod_name}': {}",
                        status.message
                    ))));
                }
                Err(_) => continue,
            }
        }
        if let Some(err) = last_port_err {
            return Err(ResolveError::Fatal(err));
        }
    }

    // 3. Fallback to Service spec.selector -> Ready pods.
    if let Some(selector) = svc.spec.as_ref().and_then(|s| s.selector.as_ref())
        && !selector.is_empty()
    {
        let label_selector = format_match_labels(selector);
        let list = pods_api
            .list(&ListParams::default().labels(&label_selector))
            .await
            .map_err(|e| classify_kube_error("pods for service", svc_name, &e))?;
        return select_endpoint_from_pods(
            &list.items,
            &format!("svc/{svc_name}"),
            &target_port,
            avoid_pod,
        );
    }

    Err(ResolveError::Retryable(format!(
        "no ready pods for svc/{svc_name}"
    )))
}

async fn resolve_workload_target(
    client: &Client,
    namespace: &str,
    label: &str,
    selector: &LabelSelector,
    remote: &RemotePort,
    avoid_pod: Option<&str>,
) -> Result<ResolvedEndpoint, ResolveError> {
    let selector_str = format_label_selector(selector).map_err(ResolveError::Fatal)?;
    let pods_api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let list = pods_api
        .list(&ListParams::default().labels(&selector_str))
        .await
        .map_err(|e| classify_kube_error("pods for", label, &e))?;
    select_endpoint_from_pods(&list.items, label, remote, avoid_pod)
}

fn select_endpoint_from_pods(
    pods: &[Pod],
    target_label: &str,
    target_port: &RemotePort,
    avoid_pod: Option<&str>,
) -> Result<ResolvedEndpoint, ResolveError> {
    let ready = ordered_ready_pods(pods, avoid_pod);
    if ready.is_empty() {
        return Err(ResolveError::Retryable(format!(
            "no ready pods for {target_label}"
        )));
    }
    let mut last_port_err = None;
    for pod in ready {
        let Some(pod_name) = pod.metadata.name.clone() else {
            continue;
        };
        match resolve_pod_port(pod, target_port) {
            Ok(container_port) => {
                return Ok(ResolvedEndpoint {
                    pod_name,
                    pod_uid: pod.metadata.uid.clone(),
                    container_port,
                });
            }
            Err(e) => last_port_err = Some(e),
        }
    }
    Err(ResolveError::Fatal(last_port_err.unwrap_or_else(|| {
        format!("no matching container port on {target_label}")
    })))
}

// ----- Pure Kubernetes resolution helpers ----------------------------------

/// Whether `pod` is Running, Ready, and not terminating.
pub fn pod_is_ready(pod: &Pod) -> bool {
    if pod.metadata.deletion_timestamp.is_some() {
        return false;
    }
    let Some(status) = pod.status.as_ref() else {
        return false;
    };
    if status.phase.as_deref() != Some("Running") {
        return false;
    }
    status.conditions.as_ref().is_some_and(|conds| {
        conds
            .iter()
            .any(|c| c.type_ == "Ready" && c.status == "True")
    })
}

/// Resolve a Service's exposed TCP port (by number or name) to its `targetPort`
/// (numeric or named container port on the backing Pod).
pub fn resolve_service_port(svc: &Service, remote: &RemotePort) -> Result<RemotePort, String> {
    let svc_name = svc.metadata.name.as_deref().unwrap_or("<unnamed>");
    let ports = svc
        .spec
        .as_ref()
        .and_then(|s| s.ports.as_deref())
        .unwrap_or(&[]);
    let matched = ports.iter().find(|p| {
        if p.protocol.as_deref().unwrap_or("TCP") != "TCP" {
            return false;
        }
        match remote {
            RemotePort::Number(n) => p.port == i32::from(*n),
            RemotePort::Name(name) => p.name.as_deref() == Some(name.as_str()),
        }
    });
    let Some(sp) = matched else {
        return Err(match remote {
            RemotePort::Number(n) => {
                format!("service '{svc_name}' does not expose TCP port {n}")
            }
            RemotePort::Name(name) => {
                format!("service '{svc_name}' has no TCP port named '{name}'")
            }
        });
    };
    match sp.target_port.as_ref() {
        Some(IntOrString::Int(n)) => u16::try_from(*n)
            .ok()
            .filter(|&p| p > 0)
            .map(RemotePort::Number)
            .ok_or_else(|| format!("service '{svc_name}' has invalid targetPort {n}")),
        Some(IntOrString::String(name)) if !name.is_empty() => Ok(RemotePort::Name(name.clone())),
        _ => u16::try_from(sp.port)
            .ok()
            .filter(|&p| p > 0)
            .map(RemotePort::Number)
            .ok_or_else(|| format!("service '{svc_name}' has invalid port {}", sp.port)),
    }
}

/// Resolve a `RemotePort` (numeric or named) against a Pod's TCP container ports.
/// Numeric ports are accepted directly (even if undeclared), matching `kubectl`.
/// Named ports search regular containers, non-terminated init containers, and
/// non-terminated ephemeral containers.
pub fn resolve_pod_port(pod: &Pod, remote: &RemotePort) -> Result<u16, String> {
    match remote {
        RemotePort::Number(n) => Ok(*n),
        RemotePort::Name(name) => {
            let pod_name = pod.metadata.name.as_deref().unwrap_or("<unnamed>");
            let Some(spec) = pod.spec.as_ref() else {
                return Err(format!("pod '{pod_name}' has no spec"));
            };
            let status = pod.status.as_ref();
            let is_terminated =
                |statuses: Option<&Vec<k8s_openapi::api::core::v1::ContainerStatus>>,
                 cname: &str| {
                    statuses.is_some_and(|list| {
                        list.iter().any(|s| {
                            s.name == cname
                                && s.state.as_ref().is_some_and(|st| st.terminated.is_some())
                        })
                    })
                };

            for c in &spec.containers {
                if let Some(port) = find_tcp_port_by_name(c.ports.as_deref(), name) {
                    return Ok(port);
                }
            }
            if let Some(inits) = spec.init_containers.as_deref() {
                let init_statuses = status.and_then(|s| s.init_container_statuses.as_ref());
                for c in inits {
                    if is_terminated(init_statuses, &c.name) {
                        continue;
                    }
                    if let Some(port) = find_tcp_port_by_name(c.ports.as_deref(), name) {
                        return Ok(port);
                    }
                }
            }
            if let Some(ephs) = spec.ephemeral_containers.as_deref() {
                let eph_statuses = status.and_then(|s| s.ephemeral_container_statuses.as_ref());
                for c in ephs {
                    if is_terminated(eph_statuses, &c.name) {
                        continue;
                    }
                    if let Some(port) = find_tcp_port_by_name(c.ports.as_deref(), name) {
                        return Ok(port);
                    }
                }
            }
            Err(format!("port '{name}' not found on pod '{pod_name}'"))
        }
    }
}

fn find_tcp_port_by_name(
    ports: Option<&[k8s_openapi::api::core::v1::ContainerPort]>,
    name: &str,
) -> Option<u16> {
    ports?.iter().find_map(|p| {
        if p.protocol.as_deref().unwrap_or("TCP") != "TCP" {
            return None;
        }
        if p.name.as_deref() != Some(name) {
            return None;
        }
        u16::try_from(p.container_port).ok().filter(|&n| n > 0)
    })
}

/// Extract Ready, non-terminating Pod names from `EndpointSlice` objects in
/// `namespace`.
pub fn extract_endpoint_slice_pods(slices: &[EndpointSlice], namespace: &str) -> Vec<String> {
    let mut out = Vec::new();
    for slice in slices {
        for ep in slice.endpoints.as_deref().unwrap_or(&[]) {
            let ready = ep
                .conditions
                .as_ref()
                .is_none_or(|c| c.ready.unwrap_or(true) && !c.terminating.unwrap_or(false));
            if !ready {
                continue;
            }
            let Some(target) = ep.target_ref.as_ref() else {
                continue;
            };
            if target.kind.as_deref() != Some("Pod") {
                continue;
            }
            if let Some(ns) = target.namespace.as_deref()
                && ns != namespace
            {
                continue;
            }
            if let Some(name) = target.name.as_deref()
                && !name.is_empty()
            {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// Extract Ready Pod names from a v1 `Endpoints` object in `namespace`.
pub fn extract_endpoints_pods(endpoints: &Endpoints, namespace: &str) -> Vec<String> {
    let mut out = Vec::new();
    for subset in endpoints.subsets.as_deref().unwrap_or(&[]) {
        for addr in subset.addresses.as_deref().unwrap_or(&[]) {
            let Some(target) = addr.target_ref.as_ref() else {
                continue;
            };
            if target.kind.as_deref() != Some("Pod") {
                continue;
            }
            if let Some(ns) = target.namespace.as_deref()
                && ns != namespace
            {
                continue;
            }
            if let Some(name) = target.name.as_deref()
                && !name.is_empty()
            {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// Deduplicate and deterministically order candidate pod names, deprioritizing
/// `avoid_pod` so failovers switch to a healthy peer when one exists.
pub fn order_candidate_pods(candidates: Vec<String>, avoid_pod: Option<&str>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut unique: Vec<String> = candidates
        .into_iter()
        .filter(|name| seen.insert(name.clone()))
        .collect();
    unique.sort_by(|a, b| {
        let a_avoid = avoid_pod.is_some_and(|av| a == av);
        let b_avoid = avoid_pod.is_some_and(|av| b == av);
        (a_avoid, a.as_str()).cmp(&(b_avoid, b.as_str()))
    });
    unique
}

/// Return Ready, non-terminating pods sorted deterministically with `avoid_pod`
/// placed last.
pub fn ordered_ready_pods<'a>(pods: &'a [Pod], avoid_pod: Option<&str>) -> Vec<&'a Pod> {
    let mut ready: Vec<&Pod> = pods.iter().filter(|p| pod_is_ready(p)).collect();
    ready.sort_by(|a, b| {
        let an = a.metadata.name.as_deref().unwrap_or("");
        let bn = b.metadata.name.as_deref().unwrap_or("");
        let a_avoid = avoid_pod.is_some_and(|av| an == av);
        let b_avoid = avoid_pod.is_some_and(|av| bn == av);
        (a_avoid, an).cmp(&(b_avoid, bn))
    });
    ready
}

/// Select the best Ready pod from `pods`, avoiding `avoid_pod` when another
/// Ready pod is available.
pub fn select_ready_pod<'a>(pods: &'a [Pod], avoid_pod: Option<&str>) -> Option<&'a Pod> {
    ordered_ready_pods(pods, avoid_pod).into_iter().next()
}

fn format_match_labels(labels: &BTreeMap<String, String>) -> String {
    labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Convert a Kubernetes `LabelSelector` (`matchLabels` + `matchExpressions`)
/// into a label selector query string.
pub fn format_label_selector(selector: &LabelSelector) -> Result<String, String> {
    let mut parts = Vec::new();
    if let Some(labels) = &selector.match_labels {
        for (k, v) in labels {
            parts.push(format!("{k}={v}"));
        }
    }
    if let Some(exprs) = &selector.match_expressions {
        for expr in exprs {
            let values = expr.values.as_deref().unwrap_or(&[]);
            match expr.operator.as_str() {
                "In" => parts.push(format!("{} in ({})", expr.key, values.join(","))),
                "NotIn" => parts.push(format!("{} notin ({})", expr.key, values.join(","))),
                "Exists" => parts.push(expr.key.clone()),
                "DoesNotExist" => parts.push(format!("!{}", expr.key)),
                op => return Err(format!("unsupported label selector operator '{op}'")),
            }
        }
    }
    if parts.is_empty() {
        return Err("empty label selector".into());
    }
    Ok(parts.join(","))
}

fn sanitize_reason(raw: &str) -> String {
    let cleaned = crate::diagnostics::printable(raw);
    let single_line = cleaned
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut out: String = single_line.chars().take(MAX_REASON_CHARS).collect();
    if single_line.chars().count() > MAX_REASON_CHARS {
        out.push('…');
    }
    out
}

// ----- Local TCP listener binding ------------------------------------------

fn bind_listeners(
    local_port: u16,
    mode: BindMode,
) -> std::io::Result<(u16, Vec<std::net::TcpListener>)> {
    match mode {
        BindMode::Ipv4Only => {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, local_port))?;
            listener.set_nonblocking(true)?;
            let actual = listener.local_addr()?.port();
            Ok((actual, vec![listener]))
        }
        BindMode::Loopback if local_port == 0 => {
            let v4 = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            v4.set_nonblocking(true)?;
            let actual = v4.local_addr()?.port();
            let mut listeners = vec![v4];
            if let Ok(v6) = std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, actual))
                && v6.set_nonblocking(true).is_ok()
            {
                listeners.push(v6);
            }
            Ok((actual, listeners))
        }
        BindMode::Loopback => {
            let mut listeners = Vec::new();
            let mut in_use = false;
            let mut last_err = None;
            for addr in [
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ] {
                match std::net::TcpListener::bind((addr, local_port)) {
                    Ok(listener) => {
                        listener.set_nonblocking(true)?;
                        listeners.push(listener);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                        in_use = true;
                        last_err = Some(e);
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            if !listeners.is_empty() {
                Ok((local_port, listeners))
            } else if in_use {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("port {local_port} is already in use"),
                ))
            } else {
                Err(last_err.unwrap_or_else(|| {
                    std::io::Error::other(format!("cannot bind local port {local_port}"))
                }))
            }
        }
    }
}

async fn accept_any(listeners: &[TcpListener]) -> std::io::Result<(TcpStream, SocketAddr)> {
    match listeners {
        [a] => a.accept().await,
        [a, b] => {
            tokio::select! {
                res = a.accept() => res,
                res = b.accept() => res,
            }
        }
        _ => std::future::pending().await,
    }
}

// ----- Handle & Supervisor -------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlMsg {
    Suspend,
    Resume,
}

/// Owns a running native port-forward task and its local listeners.
/// Dropping the handle cancels the shutdown channel and aborts the supervisor,
/// releasing the local port and closing all upstream WebSocket tunnels.
pub struct PortForwardHandle {
    local_port: u16,
    state: watch::Receiver<ForwardState>,
    shutdown: watch::Sender<bool>,
    control: mpsc::UnboundedSender<ControlMsg>,
    task: Option<JoinHandle<()>>,
}

impl PortForwardHandle {
    /// Actual bound local port (resolved when `local_port == 0`).
    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    /// Snapshot of the current live state (lock-free, safe on UI thread).
    pub fn state(&self) -> ForwardState {
        self.state.borrow().clone()
    }

    /// Subscribe to state changes.
    pub fn subscribe_state(&self) -> watch::Receiver<ForwardState> {
        self.state.clone()
    }

    /// Whether the background supervisor task has terminated.
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_some_and(JoinHandle::is_finished)
    }

    /// Cancel active upstream streams while keeping local listeners bound
    /// (called before `SIGTSTP`).
    pub fn suspend(&self) {
        let _ = self.control.send(ControlMsg::Suspend);
    }

    /// Wake the supervisor after `fg`, sleep wake, or credential renewal to
    /// immediately re-verify/re-resolve the target pod.
    pub fn resume(&self) {
        let _ = self.control.send(ControlMsg::Resume);
    }

    /// Signal clean shutdown and abort the supervisor task.
    pub fn stop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    /// Wait until this forward reaches `Active` or fails with a terminal
    /// `ForwardState::Error` (or task shutdown), up to `timeout`.
    ///
    /// Transient `ForwardState::Reconnecting` states keep waiting instead of
    /// failing on the first attempt; if `timeout` elapses first, the error
    /// includes the latest reconnect reason.
    pub async fn wait_until_ready(&self, timeout: Duration) -> Result<(), String> {
        let mut rx = self.state.clone();
        let mut last_reason: Option<String> = None;
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            let current = rx.borrow_and_update().clone();
            match current {
                ForwardState::Active { .. } => return Ok(()),
                ForwardState::Error(msg) => return Err(msg),
                ForwardState::Reconnecting { reason, .. } => {
                    if !reason.is_empty() {
                        last_reason = Some(reason);
                    }
                }
                ForwardState::Connecting => {}
            }
            tokio::select! {
                biased;
                changed = rx.changed() => {
                    if changed.is_err() {
                        return Err(last_reason.unwrap_or_else(|| {
                            "port-forward task stopped before becoming ready".into()
                        }));
                    }
                }
                _ = &mut deadline => {
                    return Err(match last_reason {
                        Some(reason) => format!("timed out waiting for port-forward: {reason}"),
                        None => "timed out waiting for port-forward to become ready".into(),
                    });
                }
            }
        }
    }

    /// Construct a deterministic mock handle for tests without binding sockets
    /// or spawning child processes.
    #[cfg(test)]
    pub fn mock(
        local_port: u16,
        initial: ForwardState,
    ) -> (
        Self,
        watch::Sender<ForwardState>,
        watch::Receiver<bool>,
        mpsc::UnboundedReceiver<ControlMsg>,
    ) {
        let (state_tx, state_rx) = watch::channel(initial);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let handle = Self {
            local_port,
            state: state_rx,
            shutdown: shutdown_tx,
            control: control_tx,
            task: None,
        };
        (handle, state_tx, shutdown_rx, control_rx)
    }

    /// Construct a mock handle backed by a finished task (for reap tests).
    #[cfg(test)]
    pub async fn mock_finished(local_port: u16, final_state: ForwardState) -> Self {
        let (state_tx, state_rx) = watch::channel(final_state);
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let (control_tx, _control_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let _keep = state_tx;
        });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        Self {
            local_port,
            state: state_rx,
            shutdown: shutdown_tx,
            control: control_tx,
            task: Some(task),
        }
    }
}

impl Drop for PortForwardHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Optional callback invoked whenever the forward's [`ForwardState`] changes
/// (e.g. to wake the TUI event loop immediately).
pub type StateNotify = Arc<dyn Fn() + Send + Sync>;

/// Bind the local loopback TCP listener(s) synchronously and spawn the
/// background native port-forwarding supervisor task.
pub fn start(
    backend: Arc<dyn PortForwardBackend>,
    namespace: String,
    target: ForwardTarget,
    ports: PortSpec,
    bind_mode: BindMode,
    timing: ForwardTiming,
    on_state_change: Option<StateNotify>,
) -> std::io::Result<PortForwardHandle> {
    let (actual_port, std_listeners) = bind_listeners(ports.local_port, bind_mode)?;
    let mut listeners = Vec::with_capacity(std_listeners.len());
    for l in std_listeners {
        listeners.push(TcpListener::from_std(l)?);
    }

    let (state_tx, state_rx) = watch::channel(ForwardState::Connecting);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (control_tx, control_rx) = mpsc::unbounded_channel();

    let task = tokio::spawn(run_supervisor(SupervisorConfig {
        backend,
        namespace,
        target,
        remote_port: ports.remote_port,
        listeners,
        timing,
        state_tx,
        shutdown_rx,
        control_rx,
        on_state_change,
    }));

    Ok(PortForwardHandle {
        local_port: actual_port,
        state: state_rx,
        shutdown: shutdown_tx,
        control: control_tx,
        task: Some(task),
    })
}

struct SupervisorConfig {
    backend: Arc<dyn PortForwardBackend>,
    namespace: String,
    target: ForwardTarget,
    remote_port: RemotePort,
    listeners: Vec<TcpListener>,
    timing: ForwardTiming,
    state_tx: watch::Sender<ForwardState>,
    shutdown_rx: watch::Receiver<bool>,
    control_rx: mpsc::UnboundedReceiver<ControlMsg>,
    on_state_change: Option<StateNotify>,
}

fn publish_state(
    tx: &watch::Sender<ForwardState>,
    notify: &Option<StateNotify>,
    state: ForwardState,
) {
    if *tx.borrow() != state {
        let _ = tx.send(state);
        if let Some(cb) = notify {
            cb();
        }
    }
}

async fn run_supervisor(mut cfg: SupervisorConfig) {
    let (endpoint_tx, endpoint_rx) = watch::channel::<Option<ResolvedEndpoint>>(None);
    let (conn_cancel_tx, conn_cancel_rx) = watch::channel::<u64>(0);
    let (failure_tx, mut failure_rx) = mpsc::unbounded_channel::<(String, String)>();
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let mut connections: JoinSet<()> = JoinSet::new();

    let mut current: Option<ResolvedEndpoint> = None;
    let mut avoid_pod: Option<String> = None;
    let mut backoff = cfg.timing.initial_backoff;
    let mut attempt: u32 = 0;
    let mut suspended = false;
    let mut in_error = false;
    let mut next_resolve_at = Instant::now();
    let mut next_health_at = Instant::now() + cfg.timing.health_interval;

    // Invariant: bound `cfg.listeners` stay open for the entire supervisor
    // lifetime and are only dropped on explicit shutdown (`shutdown_rx`).
    // Entering `in_error` (e.g. a 403 during a rollout or before exec
    // credential renewal) keeps the local port reserved so a subsequent
    // `ControlMsg::Resume` recovers onto the same port without losing it.
    loop {
        if *cfg.shutdown_rx.borrow() {
            break;
        }

        // Phase 1: Suspended or Error — keep listeners bound and wait for
        // shutdown or Resume (e.g. `fg`, sleep wake, or credential renewal).
        if suspended || in_error {
            tokio::select! {
                biased;
                _ = cfg.shutdown_rx.changed() => {
                    if *cfg.shutdown_rx.borrow() {
                        break;
                    }
                }
                Some(ctrl) = cfg.control_rx.recv() => {
                    match ctrl {
                        ControlMsg::Suspend => {
                            suspended = true;
                            bump_cancel(&conn_cancel_tx);
                        }
                        ControlMsg::Resume => {
                            suspended = false;
                            in_error = false;
                            current = None;
                            avoid_pod = None;
                            backoff = cfg.timing.initial_backoff;
                            attempt = 0;
                            next_resolve_at = Instant::now();
                            let _ = endpoint_tx.send(None);
                            bump_cancel(&conn_cancel_tx);
                        }
                    }
                }
                // Drain incoming connections while parked in `in_error` so
                // callers fail fast instead of hanging in the listen queue.
                accepted = accept_any(&cfg.listeners), if in_error && !suspended && !cfg.listeners.is_empty() => {
                    match accepted {
                        Ok((stream, _)) => drop(stream),
                        Err(_) => tokio::time::sleep(ACCEPT_ERROR_PAUSE).await,
                    }
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
            continue;
        }

        // Phase 2: Need target resolution (initial connect or reconnecting).
        if current.is_none() {
            let wait_sleep = tokio::time::sleep_until(next_resolve_at);
            tokio::pin!(wait_sleep);

            // Wait until backoff expires while still accepting local TCP
            // connections (which wait briefly on `endpoint_rx`) and handling
            // shutdown/control messages.
            let mut proceed_to_resolve = false;
            while !proceed_to_resolve {
                if *cfg.shutdown_rx.borrow() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = cfg.shutdown_rx.changed() => {
                        if *cfg.shutdown_rx.borrow() {
                            break;
                        }
                    }
                    Some(ctrl) = cfg.control_rx.recv() => {
                        match ctrl {
                            ControlMsg::Suspend => {
                                suspended = true;
                                bump_cancel(&conn_cancel_tx);
                                publish_state(
                                    &cfg.state_tx,
                                    &cfg.on_state_change,
                                    ForwardState::Reconnecting {
                                        attempt: attempt.max(1),
                                        reason: "suspended".into(),
                                    },
                                );
                                break;
                            }
                            ControlMsg::Resume => {
                                backoff = cfg.timing.initial_backoff;
                                attempt = 0;
                                next_resolve_at = Instant::now();
                                proceed_to_resolve = true;
                            }
                        }
                    }
                    _ = &mut wait_sleep => {
                        proceed_to_resolve = true;
                    }
                    accepted = accept_any(&cfg.listeners), if !cfg.listeners.is_empty() => {
                        match accepted {
                            Ok((stream, _)) => {
                                spawn_connection(
                                    &mut connections,
                                    &permits,
                                    stream,
                                    Arc::clone(&cfg.backend),
                                    cfg.namespace.clone(),
                                    endpoint_rx.clone(),
                                    cfg.shutdown_rx.clone(),
                                    conn_cancel_rx.clone(),
                                    failure_tx.clone(),
                                    cfg.timing.connect_grace,
                                );
                            }
                            Err(_) => {
                                tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                            }
                        }
                    }
                    Some(_) = connections.join_next(), if !connections.is_empty() => {}
                }
            }

            if *cfg.shutdown_rx.borrow() {
                break;
            }
            if suspended {
                continue;
            }

            // Perform target resolution, raced against shutdown/control and
            // incoming accepts so nothing stalls.
            let resolve_result = {
                let resolve_fut = cfg.backend.resolve(
                    &cfg.namespace,
                    &cfg.target,
                    &cfg.remote_port,
                    avoid_pod.as_deref(),
                );
                tokio::pin!(resolve_fut);

                loop {
                    tokio::select! {
                        biased;
                        _ = cfg.shutdown_rx.changed() => {
                            if *cfg.shutdown_rx.borrow() {
                                break None;
                            }
                        }
                        Some(ctrl) = cfg.control_rx.recv() => {
                            match ctrl {
                                ControlMsg::Suspend => {
                                    suspended = true;
                                    bump_cancel(&conn_cancel_tx);
                                    publish_state(
                                        &cfg.state_tx,
                                        &cfg.on_state_change,
                                        ForwardState::Reconnecting {
                                            attempt: attempt.max(1),
                                            reason: "suspended".into(),
                                        },
                                    );
                                    break None;
                                }
                                ControlMsg::Resume => {
                                    backoff = cfg.timing.initial_backoff;
                                }
                            }
                        }
                        res = &mut resolve_fut => break Some(res),
                        accepted = accept_any(&cfg.listeners), if !cfg.listeners.is_empty() => {
                            if let Ok((stream, _)) = accepted {
                                spawn_connection(
                                    &mut connections,
                                    &permits,
                                    stream,
                                    Arc::clone(&cfg.backend),
                                    cfg.namespace.clone(),
                                    endpoint_rx.clone(),
                                    cfg.shutdown_rx.clone(),
                                    conn_cancel_rx.clone(),
                                    failure_tx.clone(),
                                    cfg.timing.connect_grace,
                                );
                            }
                        }
                        Some(_) = connections.join_next(), if !connections.is_empty() => {}
                    }
                }
            };

            let Some(res) = resolve_result else {
                continue;
            };

            // Drain any stale failure reports queued before this resolution.
            while failure_rx.try_recv().is_ok() {}

            match res {
                Ok(ep) => {
                    attempt = 0;
                    backoff = cfg.timing.initial_backoff;
                    avoid_pod = None;
                    let state = ForwardState::Active {
                        pod: ep.pod_name.clone(),
                        remote_port: ep.container_port,
                    };
                    current = Some(ep.clone());
                    let _ = endpoint_tx.send(Some(ep));
                    publish_state(&cfg.state_tx, &cfg.on_state_change, state);
                    next_health_at = Instant::now() + cfg.timing.health_interval;
                }
                Err(ResolveError::Retryable(reason)) => {
                    attempt = attempt.saturating_add(1);
                    avoid_pod = None;
                    let _ = endpoint_tx.send(None);
                    publish_state(
                        &cfg.state_tx,
                        &cfg.on_state_change,
                        ForwardState::Reconnecting {
                            attempt,
                            reason: sanitize_reason(&reason),
                        },
                    );
                    next_resolve_at = Instant::now() + backoff;
                    backoff = backoff.saturating_mul(2).min(cfg.timing.max_backoff);
                }
                Err(ResolveError::Fatal(reason)) => {
                    in_error = true;
                    let _ = endpoint_tx.send(None);
                    bump_cancel(&conn_cancel_tx);
                    publish_state(
                        &cfg.state_tx,
                        &cfg.on_state_change,
                        ForwardState::Error(sanitize_reason(&reason)),
                    );
                }
            }
            continue;
        }

        // Phase 3: Active — accept connections, react immediately to stream
        // failures, and run periodic pod health checks.
        let health_sleep = tokio::time::sleep_until(next_health_at);
        tokio::pin!(health_sleep);

        tokio::select! {
            biased;
            _ = cfg.shutdown_rx.changed() => {
                if *cfg.shutdown_rx.borrow() {
                    break;
                }
            }
            Some(ctrl) = cfg.control_rx.recv() => {
                match ctrl {
                    ControlMsg::Suspend => {
                        suspended = true;
                        current = None;
                        avoid_pod = None;
                        let _ = endpoint_tx.send(None);
                        bump_cancel(&conn_cancel_tx);
                        publish_state(
                            &cfg.state_tx,
                            &cfg.on_state_change,
                            ForwardState::Reconnecting {
                                attempt: 1,
                                reason: "suspended".into(),
                            },
                        );
                    }
                    ControlMsg::Resume => {
                        current = None;
                        avoid_pod = None;
                        let _ = endpoint_tx.send(None);
                        bump_cancel(&conn_cancel_tx);
                        attempt = 1;
                        backoff = cfg.timing.initial_backoff;
                        publish_state(
                            &cfg.state_tx,
                            &cfg.on_state_change,
                            ForwardState::Reconnecting {
                                attempt: 1,
                                reason: "reconnecting after resume".into(),
                            },
                        );
                        next_resolve_at = Instant::now();
                    }
                }
            }
            Some((failed_pod, reason)) = failure_rx.recv() => {
                if current.as_ref().is_some_and(|ep| ep.pod_name == failed_pod) {
                    current = None;
                    let _ = endpoint_tx.send(None);
                    avoid_pod = if cfg.target.is_direct_pod() {
                        None
                    } else {
                        Some(failed_pod)
                    };
                    attempt = 1;
                    backoff = cfg.timing.initial_backoff;
                    publish_state(
                        &cfg.state_tx,
                        &cfg.on_state_change,
                        ForwardState::Reconnecting {
                            attempt: 1,
                            reason: sanitize_reason(&reason),
                        },
                    );
                    next_resolve_at = Instant::now();
                }
            }
            accepted = accept_any(&cfg.listeners), if !cfg.listeners.is_empty() => {
                match accepted {
                    Ok((stream, _)) => {
                        spawn_connection(
                            &mut connections,
                            &permits,
                            stream,
                            Arc::clone(&cfg.backend),
                            cfg.namespace.clone(),
                            endpoint_rx.clone(),
                            cfg.shutdown_rx.clone(),
                            conn_cancel_rx.clone(),
                            failure_tx.clone(),
                            cfg.timing.connect_grace,
                        );
                    }
                    Err(_) => {
                        tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                    }
                }
            }
            _ = &mut health_sleep => {
                let Some(ep) = current.clone() else {
                    continue;
                };
                let check_res = {
                    let check_fut = cfg.backend.check_pod_ready(
                        &cfg.namespace,
                        &ep.pod_name,
                        ep.pod_uid.as_deref(),
                    );
                    tokio::pin!(check_fut);
                    loop {
                        tokio::select! {
                            biased;
                            _ = cfg.shutdown_rx.changed() => {
                                if *cfg.shutdown_rx.borrow() {
                                    break None;
                                }
                            }
                            Some(ctrl) = cfg.control_rx.recv() => {
                                match ctrl {
                                    ControlMsg::Suspend => {
                                        suspended = true;
                                        current = None;
                                        let _ = endpoint_tx.send(None);
                                        bump_cancel(&conn_cancel_tx);
                                        publish_state(
                                            &cfg.state_tx,
                                            &cfg.on_state_change,
                                            ForwardState::Reconnecting {
                                                attempt: 1,
                                                reason: "suspended".into(),
                                            },
                                        );
                                        break None;
                                    }
                                    ControlMsg::Resume => {
                                        current = None;
                                        let _ = endpoint_tx.send(None);
                                        bump_cancel(&conn_cancel_tx);
                                        next_resolve_at = Instant::now();
                                        break None;
                                    }
                                }
                            }
                            res = &mut check_fut => break Some(res),
                            accepted = accept_any(&cfg.listeners), if !cfg.listeners.is_empty() => {
                                if let Ok((stream, _)) = accepted {
                                    spawn_connection(
                                        &mut connections,
                                        &permits,
                                        stream,
                                        Arc::clone(&cfg.backend),
                                        cfg.namespace.clone(),
                                        endpoint_rx.clone(),
                                        cfg.shutdown_rx.clone(),
                                        conn_cancel_rx.clone(),
                                        failure_tx.clone(),
                                        cfg.timing.connect_grace,
                                    );
                                }
                            }
                            Some(_) = connections.join_next(), if !connections.is_empty() => {}
                        }
                    }
                };

                let Some(res) = check_res else {
                    continue;
                };

                match res {
                    Ok(true) => {
                        next_health_at = Instant::now() + cfg.timing.health_interval;
                    }
                    Ok(false) => {
                        current = None;
                        let _ = endpoint_tx.send(None);
                        avoid_pod = if cfg.target.is_direct_pod() {
                            None
                        } else {
                            Some(ep.pod_name)
                        };
                        attempt = 1;
                        backoff = cfg.timing.initial_backoff;
                        publish_state(
                            &cfg.state_tx,
                            &cfg.on_state_change,
                            ForwardState::Reconnecting {
                                attempt: 1,
                                reason: "target pod is no longer ready".into(),
                            },
                        );
                        next_resolve_at = Instant::now();
                    }
                    Err(ResolveError::Fatal(reason)) => {
                        in_error = true;
                        current = None;
                        let _ = endpoint_tx.send(None);
                        bump_cancel(&conn_cancel_tx);
                        publish_state(
                            &cfg.state_tx,
                            &cfg.on_state_change,
                            ForwardState::Error(sanitize_reason(&reason)),
                        );
                    }
                    Err(ResolveError::Retryable(reason)) => {
                        current = None;
                        let _ = endpoint_tx.send(None);
                        attempt = 1;
                        backoff = cfg.timing.initial_backoff;
                        publish_state(
                            &cfg.state_tx,
                            &cfg.on_state_change,
                            ForwardState::Reconnecting {
                                attempt: 1,
                                reason: sanitize_reason(&reason),
                            },
                        );
                        next_resolve_at = Instant::now() + backoff;
                        backoff = backoff.saturating_mul(2).min(cfg.timing.max_backoff);
                    }
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    bump_cancel(&conn_cancel_tx);
    connections.abort_all();
    cfg.listeners.clear();
}

fn bump_cancel(tx: &watch::Sender<u64>) {
    tx.send_modify(|n| *n = n.wrapping_add(1));
}

#[allow(clippy::too_many_arguments)]
fn spawn_connection(
    connections: &mut JoinSet<()>,
    permits: &Arc<Semaphore>,
    stream: TcpStream,
    backend: Arc<dyn PortForwardBackend>,
    namespace: String,
    endpoint_rx: watch::Receiver<Option<ResolvedEndpoint>>,
    shutdown_rx: watch::Receiver<bool>,
    conn_cancel_rx: watch::Receiver<u64>,
    failure_tx: mpsc::UnboundedSender<(String, String)>,
    connect_grace: Duration,
) {
    let Ok(permit) = Arc::clone(permits).try_acquire_owned() else {
        crate::log_warn!(
            "portforward.connection.rejected",
            reason = "connection limit reached"
        );
        drop(stream);
        return;
    };
    let _ = stream.set_nodelay(true);
    connections.spawn(async move {
        let _permit = permit;
        handle_connection(
            stream,
            backend,
            namespace,
            endpoint_rx,
            shutdown_rx,
            conn_cancel_rx,
            failure_tx,
            connect_grace,
        )
        .await;
    });
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    local: TcpStream,
    backend: Arc<dyn PortForwardBackend>,
    namespace: String,
    mut endpoint_rx: watch::Receiver<Option<ResolvedEndpoint>>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut conn_cancel_rx: watch::Receiver<u64>,
    failure_tx: mpsc::UnboundedSender<(String, String)>,
    connect_grace: Duration,
) {
    let initial_cancel = *conn_cancel_rx.borrow();
    let Some(ep) = wait_for_endpoint(
        &mut endpoint_rx,
        &mut shutdown_rx,
        &mut conn_cancel_rx,
        initial_cancel,
        None,
        connect_grace,
    )
    .await
    else {
        return;
    };

    // Open the upstream tunnel; if it fails because the pod just died between
    // health checks, notify the supervisor and retry once against the newly
    // resolved backing pod within `connect_grace`.
    let (active_ep, mut upstream) = match open_upstream_raced(
        &*backend,
        &namespace,
        &ep,
        &mut shutdown_rx,
        &mut conn_cancel_rx,
        initial_cancel,
    )
    .await
    {
        Some(Ok(stream)) => (ep, stream),
        Some(Err(err)) => {
            let _ = failure_tx.send((ep.pod_name.clone(), err));
            let Some(next_ep) = wait_for_endpoint(
                &mut endpoint_rx,
                &mut shutdown_rx,
                &mut conn_cancel_rx,
                initial_cancel,
                Some(&ep),
                connect_grace,
            )
            .await
            else {
                return;
            };
            match open_upstream_raced(
                &*backend,
                &namespace,
                &next_ep,
                &mut shutdown_rx,
                &mut conn_cancel_rx,
                initial_cancel,
            )
            .await
            {
                Some(Ok(stream)) => (next_ep, stream),
                Some(Err(err)) => {
                    let _ = failure_tx.send((next_ep.pod_name, err));
                    return;
                }
                None => return,
            }
        }
        None => return,
    };

    let err_rx = upstream.error.take();
    let UpstreamStream {
        io: upstream_io,
        mut driver,
        ..
    } = upstream;

    let mut proxy_error: Option<String> = None;
    let mut cancelled = false;
    {
        let err_fut = async move {
            match err_rx {
                Some(rx) => rx.await.ok(),
                None => std::future::pending::<Option<String>>().await,
            }
        };
        let proxy_fut = proxy_bidirectional(local, upstream_io);
        tokio::pin!(err_fut);
        tokio::pin!(proxy_fut);

        tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => {
                cancelled = true;
            }
            _ = wait_cancel_bump(&mut conn_cancel_rx, initial_cancel) => {
                cancelled = true;
            }
            err = &mut err_fut => {
                if let Some(msg) = err {
                    proxy_error = Some(msg);
                }
            }
            outcome = &mut proxy_fut => {
                if let ProxyOutcome::UpstreamError(msg) = outcome {
                    proxy_error = Some(msg);
                }
            }
        }
        // `proxy_fut` (and the split upstream duplex halves) drop here before
        // `pf.join()` so `kube::api::Portforwarder::to_pod_loop` sees EOF.
    }

    if let Some(err) = proxy_error {
        let _ = failure_tx.send((active_ep.pod_name, err));
    }

    if !cancelled && let Some(pf) = driver.take_kube() {
        let _ = tokio::time::timeout(UPSTREAM_JOIN_GRACE, pf.join()).await;
    }
    // Otherwise `driver` drops here and `UpstreamDriver::drop` calls `pf.abort()`.
}

#[derive(Debug, PartialEq, Eq)]
enum ProxyOutcome {
    /// Clean EOF or local-side disconnect/reset — never indicates a pod failure.
    Closed,
    /// I/O error originating on the upstream pod stream.
    UpstreamError(String),
}

enum ProxySideError {
    Local,
    Upstream(std::io::Error),
}

async fn copy_half<R, W>(
    mut reader: R,
    mut writer: W,
    reader_is_upstream: bool,
) -> Result<(), ProxySideError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) => {
                if reader_is_upstream {
                    let _ = writer.shutdown().await;
                } else if let Err(e) = writer.shutdown().await {
                    return Err(ProxySideError::Upstream(e));
                }
                return Ok(());
            }
            Ok(n) => n,
            Err(e) => {
                return Err(if reader_is_upstream {
                    ProxySideError::Upstream(e)
                } else {
                    ProxySideError::Local
                });
            }
        };
        if let Err(e) = writer.write_all(&buf[..n]).await {
            return Err(if reader_is_upstream {
                ProxySideError::Local
            } else {
                ProxySideError::Upstream(e)
            });
        }
    }
}

/// Copy bytes bidirectionally between `local` and `upstream` while tracking
/// which side produced any I/O error. Local client resets or broken pipes
/// close the connection cleanly without triggering pod failover.
async fn proxy_bidirectional<L, U>(local: L, upstream: U) -> ProxyOutcome
where
    L: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    let (local_r, local_w) = tokio::io::split(local);
    let (upstream_r, upstream_w) = tokio::io::split(upstream);

    let c2s = copy_half(local_r, upstream_w, false);
    let s2c = copy_half(upstream_r, local_w, true);
    tokio::pin!(c2s);
    tokio::pin!(s2c);

    let mut c2s_done = false;
    let mut s2c_done = false;

    while !c2s_done || !s2c_done {
        tokio::select! {
            res = &mut c2s, if !c2s_done => {
                c2s_done = true;
                match res {
                    Ok(()) | Err(ProxySideError::Local) => {
                        if res.is_err() {
                            return ProxyOutcome::Closed;
                        }
                    }
                    Err(ProxySideError::Upstream(e)) => {
                        // If upstream already closed cleanly with EOF, a late
                        // client write hitting BrokenPipe is normal teardown.
                        if s2c_done
                            && matches!(
                                e.kind(),
                                std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::NotConnected
                                    | std::io::ErrorKind::ConnectionReset
                            )
                        {
                            return ProxyOutcome::Closed;
                        }
                        return ProxyOutcome::UpstreamError(sanitize_reason(&e.to_string()));
                    }
                }
            }
            res = &mut s2c, if !s2c_done => {
                s2c_done = true;
                match res {
                    Ok(()) => {}
                    Err(ProxySideError::Local) => return ProxyOutcome::Closed,
                    Err(ProxySideError::Upstream(e)) => {
                        return ProxyOutcome::UpstreamError(sanitize_reason(&e.to_string()));
                    }
                }
            }
        }
    }

    ProxyOutcome::Closed
}

async fn open_upstream_raced(
    backend: &dyn PortForwardBackend,
    namespace: &str,
    ep: &ResolvedEndpoint,
    shutdown_rx: &mut watch::Receiver<bool>,
    conn_cancel_rx: &mut watch::Receiver<u64>,
    initial_cancel: u64,
) -> Option<Result<UpstreamStream, String>> {
    let fut = backend.open_stream(namespace, &ep.pod_name, ep.container_port);
    tokio::pin!(fut);
    tokio::select! {
        biased;
        _ = wait_shutdown(shutdown_rx) => None,
        _ = wait_cancel_bump(conn_cancel_rx, initial_cancel) => None,
        res = &mut fut => Some(res),
    }
}

async fn wait_for_endpoint(
    endpoint_rx: &mut watch::Receiver<Option<ResolvedEndpoint>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    conn_cancel_rx: &mut watch::Receiver<u64>,
    initial_cancel: u64,
    skip: Option<&ResolvedEndpoint>,
    grace: Duration,
) -> Option<ResolvedEndpoint> {
    let deadline = tokio::time::sleep(grace);
    tokio::pin!(deadline);
    // Mark current value seen when skipping a just-failed endpoint so we wait
    // for the supervisor to publish a fresh resolution.
    let mut saw_clear = skip.is_none();
    loop {
        if *shutdown_rx.borrow() || *conn_cancel_rx.borrow() != initial_cancel {
            return None;
        }
        {
            let current = endpoint_rx.borrow_and_update().clone();
            match current {
                Some(ep) if saw_clear || skip != Some(&ep) => return Some(ep),
                None => saw_clear = true,
                Some(_) => {}
            }
        }
        tokio::select! {
            biased;
            _ = wait_shutdown(shutdown_rx) => return None,
            _ = wait_cancel_bump(conn_cancel_rx, initial_cancel) => return None,
            _ = &mut deadline => return None,
            changed = endpoint_rx.changed() => {
                if changed.is_err() {
                    return None;
                }
            }
        }
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_cancel_bump(rx: &mut watch::Receiver<u64>, initial: u64) {
    while *rx.borrow_and_update() == initial {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use k8s_openapi::api::core::v1::{
        Container, ContainerPort, ContainerState, ContainerStateTerminated, ContainerStatus,
        EndpointAddress, EndpointSubset, EphemeralContainer, ObjectReference, PodCondition,
        PodSpec, PodStatus, ServicePort, ServiceSpec,
    };
    use k8s_openapi::api::discovery::v1::{Endpoint, EndpointConditions};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{
        LabelSelectorRequirement, ObjectMeta, Time,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    fn make_pod(name: &str, uid: &str, ready: bool, terminating: bool) -> Pod {
        Pod {
            metadata: ObjectMeta {
                name: Some(name.into()),
                namespace: Some("default".into()),
                uid: Some(uid.into()),
                deletion_timestamp: terminating
                    .then_some(Time(k8s_openapi::jiff::Timestamp::UNIX_EPOCH)),
                ..Default::default()
            },
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: "app".into(),
                    ports: Some(vec![
                        ContainerPort {
                            name: Some("http-web".into()),
                            container_port: 8080,
                            protocol: Some("TCP".into()),
                            ..Default::default()
                        },
                        ContainerPort {
                            name: Some("dns".into()),
                            container_port: 5353,
                            protocol: Some("UDP".into()),
                            ..Default::default()
                        },
                    ]),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            status: Some(PodStatus {
                phase: Some("Running".into()),
                conditions: Some(vec![PodCondition {
                    type_: "Ready".into(),
                    status: if ready { "True" } else { "False" }.into(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn parse_targets_and_port_specs() {
        assert_eq!(
            ForwardTarget::parse("pod/web").unwrap(),
            ForwardTarget::Pod("web".into())
        );
        assert_eq!(
            ForwardTarget::parse("web").unwrap(),
            ForwardTarget::Pod("web".into())
        );
        assert_eq!(
            ForwardTarget::parse("svc/api").unwrap(),
            ForwardTarget::Service("api".into())
        );
        assert_eq!(
            ForwardTarget::parse("services/api").unwrap(),
            ForwardTarget::Service("api".into())
        );
        assert_eq!(
            ForwardTarget::parse("deploy/worker").unwrap(),
            ForwardTarget::Deployment("worker".into())
        );
        assert_eq!(
            ForwardTarget::parse("sts/db").unwrap(),
            ForwardTarget::StatefulSet("db".into())
        );
        assert_eq!(
            ForwardTarget::parse("ds/agent").unwrap(),
            ForwardTarget::DaemonSet("agent".into())
        );
        assert_eq!(
            ForwardTarget::parse("rs/web-abc").unwrap(),
            ForwardTarget::ReplicaSet("web-abc".into())
        );
        assert!(ForwardTarget::parse("").is_err());
        assert!(ForwardTarget::parse("svc/").is_err());
        assert!(ForwardTarget::parse("configmap/foo").is_err());
        assert!(ForwardTarget::parse("pod/a/b").is_err());

        assert_eq!(
            PortSpec::parse("8080:80").unwrap(),
            PortSpec {
                local_port: 8080,
                remote_port: RemotePort::Number(80),
            }
        );
        assert_eq!(
            PortSpec::parse(":http-alt").unwrap(),
            PortSpec {
                local_port: 0,
                remote_port: RemotePort::Name("http-alt".into()),
            }
        );
        assert_eq!(
            PortSpec::parse("9090").unwrap(),
            PortSpec {
                local_port: 9090,
                remote_port: RemotePort::Number(9090),
            }
        );
        assert!(PortSpec::parse("0").is_err());
        assert!(PortSpec::parse("8080:0").is_err());
        assert!(PortSpec::parse("8080:BAD_PORT").is_err());
        assert!(PortSpec::parse("1:2:3").is_err());
    }

    #[test]
    fn service_port_maps_numeric_named_and_default_target_ports() {
        let svc = Service {
            metadata: ObjectMeta {
                name: Some("web".into()),
                ..Default::default()
            },
            spec: Some(ServiceSpec {
                ports: Some(vec![
                    ServicePort {
                        name: Some("http".into()),
                        port: 80,
                        target_port: Some(IntOrString::String("http-web".into())),
                        protocol: Some("TCP".into()),
                        ..Default::default()
                    },
                    ServicePort {
                        name: Some("metrics".into()),
                        port: 9090,
                        target_port: Some(IntOrString::Int(9100)),
                        protocol: None, // defaults to TCP
                        ..Default::default()
                    },
                    ServicePort {
                        name: Some("grpc".into()),
                        port: 50051,
                        target_port: None, // defaults to port
                        protocol: Some("TCP".into()),
                        ..Default::default()
                    },
                    ServicePort {
                        name: Some("dns".into()),
                        port: 53,
                        target_port: Some(IntOrString::Int(5353)),
                        protocol: Some("UDP".into()),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };

        assert_eq!(
            resolve_service_port(&svc, &RemotePort::Number(80)).unwrap(),
            RemotePort::Name("http-web".into())
        );
        assert_eq!(
            resolve_service_port(&svc, &RemotePort::Name("http".into())).unwrap(),
            RemotePort::Name("http-web".into())
        );
        assert_eq!(
            resolve_service_port(&svc, &RemotePort::Number(9090)).unwrap(),
            RemotePort::Number(9100)
        );
        assert_eq!(
            resolve_service_port(&svc, &RemotePort::Number(50051)).unwrap(),
            RemotePort::Number(50051)
        );
        // UDP port 53 is ignored.
        assert!(resolve_service_port(&svc, &RemotePort::Number(53)).is_err());
        assert!(resolve_service_port(&svc, &RemotePort::Name("missing".into())).is_err());
    }

    #[test]
    fn pod_port_resolves_named_ports_and_skips_terminated_and_udp() {
        let mut pod = make_pod("web-0", "u1", true, false);
        let spec = pod.spec.as_mut().unwrap();
        spec.init_containers = Some(vec![
            Container {
                name: "sidecar".into(),
                ports: Some(vec![ContainerPort {
                    name: Some("proxy".into()),
                    container_port: 15000,
                    protocol: Some("TCP".into()),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            Container {
                name: "init-done".into(),
                ports: Some(vec![ContainerPort {
                    name: Some("old-init".into()),
                    container_port: 16000,
                    protocol: Some("TCP".into()),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        ]);
        spec.ephemeral_containers = Some(vec![EphemeralContainer {
            name: "debug".into(),
            ports: Some(vec![ContainerPort {
                name: Some("dbg".into()),
                container_port: 2222,
                protocol: Some("TCP".into()),
                ..Default::default()
            }]),
            ..Default::default()
        }]);
        let status = pod.status.as_mut().unwrap();
        status.init_container_statuses = Some(vec![ContainerStatus {
            name: "init-done".into(),
            state: Some(ContainerState {
                terminated: Some(ContainerStateTerminated::default()),
                ..Default::default()
            }),
            ..Default::default()
        }]);

        assert_eq!(
            resolve_pod_port(&pod, &RemotePort::Number(9999)).unwrap(),
            9999
        );
        assert_eq!(
            resolve_pod_port(&pod, &RemotePort::Name("http-web".into())).unwrap(),
            8080
        );
        assert_eq!(
            resolve_pod_port(&pod, &RemotePort::Name("proxy".into())).unwrap(),
            15000
        );
        assert_eq!(
            resolve_pod_port(&pod, &RemotePort::Name("dbg".into())).unwrap(),
            2222
        );
        // Terminated init container port and UDP port are rejected.
        assert!(resolve_pod_port(&pod, &RemotePort::Name("old-init".into())).is_err());
        assert!(resolve_pod_port(&pod, &RemotePort::Name("dns".into())).is_err());
    }

    #[test]
    fn service_pod_selection_prefers_ready_and_avoids_failed_pod() {
        let p_not_ready = make_pod("api-a", "u1", false, false);
        let p_term = make_pod("api-b", "u2", true, true);
        let p_ready_1 = make_pod("api-c", "u3", true, false);
        let p_ready_2 = make_pod("api-d", "u4", true, false);
        let pods = vec![p_not_ready, p_term, p_ready_1, p_ready_2];

        assert_eq!(
            select_ready_pod(&pods, None)
                .unwrap()
                .metadata
                .name
                .as_deref(),
            Some("api-c")
        );
        // Failover avoids api-c and picks api-d.
        assert_eq!(
            select_ready_pod(&pods, Some("api-c"))
                .unwrap()
                .metadata
                .name
                .as_deref(),
            Some("api-d")
        );
        // When only one pod is ready, avoiding it still falls back to it.
        let single = vec![make_pod("api-only", "u5", true, false)];
        assert_eq!(
            select_ready_pod(&single, Some("api-only"))
                .unwrap()
                .metadata
                .name
                .as_deref(),
            Some("api-only")
        );
    }

    #[test]
    fn endpoint_slice_and_endpoints_extract_only_ready_same_ns_pods() {
        let slice = EndpointSlice {
            address_type: "IPv4".into(),
            endpoints: Some(vec![
                Endpoint {
                    addresses: vec!["10.0.0.1".into()],
                    conditions: Some(EndpointConditions {
                        ready: Some(false),
                        ..Default::default()
                    }),
                    target_ref: Some(ObjectReference {
                        kind: Some("Pod".into()),
                        name: Some("not-ready".into()),
                        namespace: Some("default".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Endpoint {
                    addresses: vec!["10.0.0.2".into()],
                    conditions: Some(EndpointConditions {
                        ready: Some(true),
                        terminating: Some(true),
                        ..Default::default()
                    }),
                    target_ref: Some(ObjectReference {
                        kind: Some("Pod".into()),
                        name: Some("terminating".into()),
                        namespace: Some("default".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Endpoint {
                    addresses: vec!["10.0.0.3".into()],
                    conditions: Some(EndpointConditions {
                        ready: Some(true),
                        ..Default::default()
                    }),
                    target_ref: Some(ObjectReference {
                        kind: Some("Pod".into()),
                        name: Some("other-ns".into()),
                        namespace: Some("kube-system".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Endpoint {
                    addresses: vec!["10.0.0.4".into()],
                    conditions: Some(EndpointConditions {
                        ready: Some(true),
                        ..Default::default()
                    }),
                    target_ref: Some(ObjectReference {
                        kind: Some("Pod".into()),
                        name: Some("healthy-b".into()),
                        namespace: Some("default".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Endpoint {
                    addresses: vec!["10.0.0.5".into()],
                    conditions: None, // nil conditions means ready in EndpointSlice
                    target_ref: Some(ObjectReference {
                        kind: Some("Pod".into()),
                        name: Some("healthy-a".into()),
                        namespace: Some("default".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let names = order_candidate_pods(
            extract_endpoint_slice_pods(&[slice], "default"),
            Some("healthy-a"),
        );
        assert_eq!(names, vec!["healthy-b", "healthy-a"]);

        let ep = Endpoints {
            subsets: Some(vec![EndpointSubset {
                addresses: Some(vec![EndpointAddress {
                    ip: "10.0.0.9".into(),
                    target_ref: Some(ObjectReference {
                        kind: Some("Pod".into()),
                        name: Some("legacy-pod".into()),
                        namespace: Some("default".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                not_ready_addresses: Some(vec![EndpointAddress {
                    ip: "10.0.0.10".into(),
                    target_ref: Some(ObjectReference {
                        kind: Some("Pod".into()),
                        name: Some("unready-pod".into()),
                        namespace: Some("default".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(extract_endpoints_pods(&ep, "default"), vec!["legacy-pod"]);
    }

    #[test]
    fn label_selector_formats_match_labels_and_expressions() {
        let mut labels = BTreeMap::new();
        labels.insert("app".into(), "web".into());
        let selector = LabelSelector {
            match_labels: Some(labels),
            match_expressions: Some(vec![
                LabelSelectorRequirement {
                    key: "tier".into(),
                    operator: "In".into(),
                    values: Some(vec!["frontend".into(), "edge".into()]),
                },
                LabelSelectorRequirement {
                    key: "canary".into(),
                    operator: "DoesNotExist".into(),
                    values: None,
                },
            ]),
        };
        assert_eq!(
            format_label_selector(&selector).unwrap(),
            "app=web,tier in (frontend,edge),!canary"
        );
    }

    // ----- Deterministic mock backend for end-to-end TCP proxy tests -------

    struct MockBackendState {
        resolve_result: Result<ResolvedEndpoint, ResolveError>,
        healthy: bool,
        fail_open_for_pod: Option<String>,
        echo_prefix: bool,
    }

    struct MockBackend {
        inner: Mutex<MockBackendState>,
        resolve_calls: AtomicUsize,
        open_calls: AtomicUsize,
    }

    impl MockBackend {
        fn new(resolve_result: Result<ResolvedEndpoint, ResolveError>) -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new(MockBackendState {
                    resolve_result,
                    healthy: true,
                    fail_open_for_pod: None,
                    echo_prefix: true,
                }),
                resolve_calls: AtomicUsize::new(0),
                open_calls: AtomicUsize::new(0),
            })
        }

        fn set_endpoint(&self, ep: Result<ResolvedEndpoint, ResolveError>) {
            self.inner.lock().unwrap().resolve_result = ep;
        }

        fn set_healthy(&self, healthy: bool) {
            self.inner.lock().unwrap().healthy = healthy;
        }

        fn set_fail_open_for_pod(&self, pod: Option<String>) {
            self.inner.lock().unwrap().fail_open_for_pod = pod;
        }
    }

    impl PortForwardBackend for MockBackend {
        fn resolve<'a>(
            &'a self,
            _namespace: &'a str,
            _target: &'a ForwardTarget,
            _remote: &'a RemotePort,
            _avoid_pod: Option<&'a str>,
        ) -> BoxFuture<'a, Result<ResolvedEndpoint, ResolveError>> {
            Box::pin(async move {
                self.resolve_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.lock().unwrap().resolve_result.clone()
            })
        }

        fn open_stream<'a>(
            &'a self,
            _namespace: &'a str,
            pod: &'a str,
            port: u16,
        ) -> BoxFuture<'a, Result<UpstreamStream, String>> {
            let pod = pod.to_string();
            Box::pin(async move {
                self.open_calls.fetch_add(1, Ordering::SeqCst);
                let (fail, echo_prefix) = {
                    let g = self.inner.lock().unwrap();
                    (
                        g.fail_open_for_pod.as_deref() == Some(pod.as_str()),
                        g.echo_prefix,
                    )
                };
                if fail {
                    return Err(format!("pod {pod} died"));
                }
                let (client_io, mut server_io) = tokio::io::duplex(4096);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = server_io.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if echo_prefix {
                            let tag = format!("{pod}:{port}:");
                            if server_io.write_all(tag.as_bytes()).await.is_err() {
                                break;
                            }
                        }
                        if server_io.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                    let _ = server_io.shutdown().await;
                });
                Ok(UpstreamStream::from_io(client_io))
            })
        }

        fn check_pod_ready<'a>(
            &'a self,
            _namespace: &'a str,
            _pod: &'a str,
            _expected_uid: Option<&'a str>,
        ) -> BoxFuture<'a, Result<bool, ResolveError>> {
            Box::pin(async move { Ok(self.inner.lock().unwrap().healthy) })
        }
    }

    fn fast_timing() -> ForwardTiming {
        ForwardTiming {
            initial_backoff: Duration::from_millis(15),
            max_backoff: Duration::from_millis(60),
            health_interval: Duration::from_millis(40),
            connect_grace: Duration::from_secs(2),
        }
    }

    async fn wait_state<F>(handle: &PortForwardHandle, mut pred: F) -> ForwardState
    where
        F: FnMut(&ForwardState) -> bool,
    {
        let mut rx = handle.subscribe_state();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let st = rx.borrow_and_update().clone();
                if pred(&st) {
                    return st;
                }
                rx.changed().await.expect("state channel closed");
            }
        })
        .await
        .expect("timed out waiting for forward state")
    }

    async fn roundtrip(port: u16, msg: &[u8]) -> String {
        let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .expect("connect to local listener");
        conn.write_all(msg).await.unwrap();
        conn.shutdown().await.unwrap();
        let mut out = String::new();
        conn.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn proxies_concurrent_tcp_connections_bidirectionally() {
        let backend = MockBackend::new(Ok(ResolvedEndpoint {
            pod_name: "web-0".into(),
            pod_uid: Some("uid-1".into()),
            container_port: 8080,
        }));
        let handle = start(
            backend,
            "default".into(),
            ForwardTarget::Pod("web-0".into()),
            PortSpec {
                local_port: 0,
                remote_port: RemotePort::Number(8080),
            },
            BindMode::Ipv4Only,
            fast_timing(),
            None,
        )
        .unwrap();

        let st = wait_state(&handle, ForwardState::is_active).await;
        assert_eq!(
            st,
            ForwardState::Active {
                pod: "web-0".into(),
                remote_port: 8080,
            }
        );

        let port = handle.local_port();
        let (a, b, c) = tokio::join!(
            roundtrip(port, b"one"),
            roundtrip(port, b"two"),
            roundtrip(port, b"three"),
        );
        assert_eq!(a, "web-0:8080:one");
        assert_eq!(b, "web-0:8080:two");
        assert_eq!(c, "web-0:8080:three");
    }

    #[tokio::test]
    async fn service_reconnects_to_new_pod_while_keeping_listener_bound() {
        let backend = MockBackend::new(Ok(ResolvedEndpoint {
            pod_name: "api-v1".into(),
            pod_uid: Some("uid-1".into()),
            container_port: 8080,
        }));
        let handle = start(
            Arc::clone(&backend) as Arc<dyn PortForwardBackend>,
            "default".into(),
            ForwardTarget::Service("api".into()),
            PortSpec {
                local_port: 0,
                remote_port: RemotePort::Name("http".into()),
            },
            BindMode::Ipv4Only,
            fast_timing(),
            None,
        )
        .unwrap();

        wait_state(&handle, ForwardState::is_active).await;
        let port = handle.local_port();
        assert_eq!(roundtrip(port, b"before").await, "api-v1:8080:before");

        // Simulate rollout: api-v1 fails on open and api-v2 is the new Ready pod.
        backend.set_fail_open_for_pod(Some("api-v1".into()));
        backend.set_endpoint(Ok(ResolvedEndpoint {
            pod_name: "api-v2".into(),
            pod_uid: Some("uid-2".into()),
            container_port: 8081,
        }));

        // Even the connection that triggers failover retries seamlessly onto api-v2!
        assert_eq!(roundtrip(port, b"during").await, "api-v2:8081:during");
        let st = wait_state(
            &handle,
            |s| matches!(s, ForwardState::Active { pod, remote_port: 8081 } if pod == "api-v2"),
        )
        .await;
        assert_eq!(
            st,
            ForwardState::Active {
                pod: "api-v2".into(),
                remote_port: 8081,
            }
        );
    }

    #[tokio::test]
    async fn pod_restart_enters_reconnecting_and_recovers_when_ready() {
        let backend = MockBackend::new(Ok(ResolvedEndpoint {
            pod_name: "db-0".into(),
            pod_uid: Some("uid-1".into()),
            container_port: 5432,
        }));
        let handle = start(
            Arc::clone(&backend) as Arc<dyn PortForwardBackend>,
            "default".into(),
            ForwardTarget::Pod("db-0".into()),
            PortSpec {
                local_port: 0,
                remote_port: RemotePort::Number(5432),
            },
            BindMode::Ipv4Only,
            fast_timing(),
            None,
        )
        .unwrap();

        wait_state(&handle, ForwardState::is_active).await;

        // Pod becomes NotReady -> health check transitions to Reconnecting.
        backend.set_healthy(false);
        backend.set_endpoint(Err(ResolveError::Retryable(
            "pod 'db-0' is not ready".into(),
        )));
        let st = wait_state(&handle, |s| matches!(s, ForwardState::Reconnecting { .. })).await;
        assert!(matches!(st, ForwardState::Reconnecting { .. }));

        // Pod comes back Ready -> automatically transitions back to Active.
        backend.set_healthy(true);
        backend.set_endpoint(Ok(ResolvedEndpoint {
            pod_name: "db-0".into(),
            pod_uid: Some("uid-2".into()),
            container_port: 5432,
        }));
        wait_state(&handle, ForwardState::is_active).await;
        assert_eq!(
            roundtrip(handle.local_port(), b"ping").await,
            "db-0:5432:ping"
        );
    }

    #[tokio::test]
    async fn fatal_error_keeps_listener_bound_and_recovers_on_resume() {
        let backend = MockBackend::new(Ok(ResolvedEndpoint {
            pod_name: "api-v1".into(),
            pod_uid: Some("uid-1".into()),
            container_port: 8080,
        }));
        let mut handle = start(
            Arc::clone(&backend) as Arc<dyn PortForwardBackend>,
            "default".into(),
            ForwardTarget::Service("api".into()),
            PortSpec {
                local_port: 0,
                remote_port: RemotePort::Number(80),
            },
            BindMode::Ipv4Only,
            fast_timing(),
            None,
        )
        .unwrap();

        wait_state(&handle, ForwardState::is_active).await;
        let port = handle.local_port();
        assert_eq!(roundtrip(port, b"before").await, "api-v1:8080:before");

        // Simulate a 403 Forbidden during a rollout / credential expiry.
        backend.set_healthy(false);
        backend.set_endpoint(Err(ResolveError::Fatal("forbidden: 403".into())));
        let st = wait_state(&handle, ForwardState::is_error).await;
        assert_eq!(st, ForwardState::Error("forbidden: 403".into()));

        // Local listener MUST remain bound while parked in Error so the port
        // cannot be stolen by another process during rollout or token refresh.
        assert!(
            std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_err(),
            "local listener must stay bound on Fatal resolve error"
        );
        // Incoming connections fail fast (immediate EOF) instead of hanging.
        let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .expect("listener still accepts while parked in Error");
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), conn.read_to_end(&mut buf))
            .await
            .expect("connection should close promptly while in Error")
            .unwrap();
        assert!(buf.is_empty());

        // Credential renewal / Resume recovers onto the new pod on the SAME port.
        backend.set_healthy(true);
        backend.set_endpoint(Ok(ResolvedEndpoint {
            pod_name: "api-v2".into(),
            pod_uid: Some("uid-2".into()),
            container_port: 8080,
        }));
        handle.resume();
        wait_state(
            &handle,
            |s| matches!(s, ForwardState::Active { pod, .. } if pod == "api-v2"),
        )
        .await;
        assert_eq!(roundtrip(port, b"recovered").await, "api-v2:8080:recovered");

        // Stopping releases the listener cleanly.
        handle.stop();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
    }

    #[tokio::test]
    async fn local_client_reset_does_not_trigger_failover() {
        use std::task::{Context, Poll};

        struct FailReadStream(std::io::ErrorKind);
        impl AsyncRead for FailReadStream {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Err(std::io::Error::new(self.0, "simulated reset")))
            }
        }
        impl AsyncWrite for FailReadStream {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        // 1. Direct proxy_bidirectional check: local reset -> Closed (not UpstreamError).
        let (upstream_a, _upstream_b) = tokio::io::duplex(1024);
        let outcome = proxy_bidirectional(
            FailReadStream(std::io::ErrorKind::ConnectionReset),
            upstream_a,
        )
        .await;
        assert_eq!(outcome, ProxyOutcome::Closed);

        // 2. Direct proxy_bidirectional check: upstream reset -> UpstreamError.
        let (local_a, _local_b) = tokio::io::duplex(1024);
        let outcome =
            proxy_bidirectional(local_a, FailReadStream(std::io::ErrorKind::ConnectionReset)).await;
        assert!(matches!(outcome, ProxyOutcome::UpstreamError(_)));

        // 3. End-to-end supervisor check: abrupt local disconnect with unread
        //    response bytes leaves the forward Active on the same pod with zero
        //    re-resolves.
        let backend = MockBackend::new(Ok(ResolvedEndpoint {
            pod_name: "web-0".into(),
            pod_uid: Some("uid-1".into()),
            container_port: 8080,
        }));
        let handle = start(
            Arc::clone(&backend) as Arc<dyn PortForwardBackend>,
            "default".into(),
            ForwardTarget::Service("web".into()),
            PortSpec {
                local_port: 0,
                remote_port: RemotePort::Number(80),
            },
            BindMode::Ipv4Only,
            ForwardTiming {
                initial_backoff: Duration::from_millis(15),
                max_backoff: Duration::from_millis(60),
                health_interval: Duration::from_secs(60),
                connect_grace: Duration::from_secs(2),
            },
            None,
        )
        .unwrap();

        wait_state(&handle, ForwardState::is_active).await;
        let port = handle.local_port();
        assert_eq!(backend.resolve_calls.load(Ordering::SeqCst), 1);

        // Trigger abrupt local disconnect while echoed bytes are in flight.
        for _ in 0..3 {
            let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
            conn.write_all(&vec![b'x'; 2048]).await.unwrap();
            drop(conn);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;

        assert_eq!(
            handle.state(),
            ForwardState::Active {
                pod: "web-0".into(),
                remote_port: 8080,
            }
        );
        assert_eq!(
            backend.resolve_calls.load(Ordering::SeqCst),
            1,
            "local disconnect must not trigger pod failover"
        );
        assert_eq!(
            roundtrip(port, b"still-here").await,
            "web-0:8080:still-here"
        );
    }

    #[tokio::test]
    async fn wait_until_ready_survives_reconnecting_and_reports_reason_on_timeout() {
        // 1. Starts with a transient retryable error -> enters Reconnecting ->
        //    becomes Ready -> wait_until_ready succeeds.
        let backend = MockBackend::new(Err(ResolveError::Retryable(
            "no ready pods for svc/api".into(),
        )));
        let handle = start(
            Arc::clone(&backend) as Arc<dyn PortForwardBackend>,
            "default".into(),
            ForwardTarget::Service("api".into()),
            PortSpec {
                local_port: 0,
                remote_port: RemotePort::Number(80),
            },
            BindMode::Ipv4Only,
            fast_timing(),
            None,
        )
        .unwrap();

        wait_state(&handle, |s| matches!(s, ForwardState::Reconnecting { .. })).await;
        let backend_bg = Arc::clone(&backend);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            backend_bg.set_endpoint(Ok(ResolvedEndpoint {
                pod_name: "api-0".into(),
                pod_uid: Some("uid-1".into()),
                container_port: 8080,
            }));
        });
        handle
            .wait_until_ready(Duration::from_secs(2))
            .await
            .expect("wait_until_ready should succeed once pod becomes Ready");

        // 2. Stays in Reconnecting past timeout -> error includes the last reason.
        let stuck = MockBackend::new(Err(ResolveError::Retryable("waiting for rollout".into())));
        let stuck_handle = start(
            stuck,
            "default".into(),
            ForwardTarget::Service("api".into()),
            PortSpec {
                local_port: 0,
                remote_port: RemotePort::Number(80),
            },
            BindMode::Ipv4Only,
            fast_timing(),
            None,
        )
        .unwrap();
        let err = stuck_handle
            .wait_until_ready(Duration::from_millis(60))
            .await
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(err.contains("waiting for rollout"), "{err}");
    }

    #[tokio::test]
    async fn suspend_and_resume_reconnects_cleanly_and_stop_releases_port() {
        let backend = MockBackend::new(Ok(ResolvedEndpoint {
            pod_name: "web-0".into(),
            pod_uid: Some("uid-1".into()),
            container_port: 8080,
        }));
        let mut handle = start(
            Arc::clone(&backend) as Arc<dyn PortForwardBackend>,
            "default".into(),
            ForwardTarget::Pod("web-0".into()),
            PortSpec {
                local_port: 0,
                remote_port: RemotePort::Number(8080),
            },
            BindMode::Ipv4Only,
            fast_timing(),
            None,
        )
        .unwrap();

        wait_state(&handle, ForwardState::is_active).await;
        let port = handle.local_port();

        handle.suspend();
        wait_state(
            &handle,
            |s| matches!(s, ForwardState::Reconnecting { reason, .. } if reason == "suspended"),
        )
        .await;

        handle.resume();
        wait_state(&handle, ForwardState::is_active).await;
        assert_eq!(roundtrip(port, b"after-fg").await, "web-0:8080:after-fg");

        handle.stop();
        // Give the aborted task a yield to drop its TcpListener cleanly.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
    }
}
