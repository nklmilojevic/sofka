//! Deterministic "why is this unhealthy?" analysis.
//!
//! Given a selected object plus the evidence gathered around it (its owned
//! pods and recent events), [`explain`] correlates the usual Kubernetes
//! failure modes — stalled rollouts, unschedulable pods, image-pull errors,
//! crash loops, OOM kills, and failing probes — into a ranked list of
//! [`Finding`]s. Every conclusion carries the condition, replica count,
//! container state, or event that supports it, and no external service or AI
//! is involved.
//!
//! This module is pure: it reads `DynamicObject`s and produces findings, so it
//! is unit-tested without a cluster. The app layer ([`crate::app`]) gathers the
//! evidence and renders the findings; [`Finding::target`] lets the view jump
//! straight to the resource behind a line.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use k8s_openapi::jiff::Timestamp;
use kube::core::DynamicObject;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde_json::Value;
use x509_parser::prelude::{FromDer, X509Certificate};

/// Severity/role of a finding line, driving its color and whether it reads as a
/// heading, a supporting fact, or a problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Section heading (`Rollout`, `Blocking objects`, `Recent evidence`).
    Heading,
    /// Neutral supporting fact.
    Info,
    /// Everything looks healthy.
    Good,
    /// A degraded-but-not-fatal signal.
    Warn,
    /// A fatal signal — the thing that's actually broken.
    Critical,
    /// A raw event / log line quoted as evidence.
    Evidence,
}

/// A resource a finding points at, so the view can jump straight to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub plural: String,
    pub namespace: Option<String>,
    pub name: String,
}

/// One line of the explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub indent: u8,
    pub level: Level,
    pub text: String,
    /// The resource this line is about, when jumping to it makes sense.
    pub target: Option<Target>,
}

impl Finding {
    fn new(indent: u8, level: Level, text: impl Into<String>) -> Self {
        Finding {
            indent,
            level,
            text: text.into(),
            target: None,
        }
    }

    pub fn with_target(mut self, target: Target) -> Self {
        self.target = Some(target);
        self
    }
}

/// Result of attempting to fetch a specific referenced Kubernetes object.
#[derive(Debug, Clone)]
pub enum Lookup<T> {
    /// Object was fetched and exists.
    Found(T),
    /// Server confirmed the object does not exist (HTTP 404).
    NotFound,
    /// Could not verify (RBAC 403, CRD unavailable, network error, or lookup cap).
    Unknown(String),
}

/// Result of attempting to list related Kubernetes objects.
#[derive(Debug, Clone)]
pub enum Listed {
    /// List succeeded (may be empty).
    Items(Vec<DynamicObject>),
    /// List failed (RBAC, CRD unavailable, network error) or was not attempted.
    Unavailable(String),
}

/// Endpoint readiness summary for one Service (derived from EndpointSlices or
/// core `Endpoints`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointSummary {
    /// EndpointSlices or Endpoints were read successfully.
    Counts { ready: usize, unready: usize },
    /// Neither EndpointSlices nor Endpoints could be read.
    Unknown(String),
}

/// A lookup paired with its resolved plural (when known) for drill-down navigation.
pub type ResolvedLookup = (Option<String>, Lookup<DynamicObject>);

/// Map key `(kind, namespace, name)` for referenced External Secrets stores.
pub type StoreKey = (String, String, String);

/// Additional evidence for networking, scaling, disruption, and CRD explainers.
#[derive(Debug, Default)]
pub struct ExtraEvidence {
    /// Reference time for certificate expiry checks (`None` uses current time).
    pub now: Option<Timestamp>,
    /// EndpointSlices for a Service (`kubernetes.io/service-name=<name>`).
    pub endpoint_slices: Option<Listed>,
    /// Fallback core v1 Endpoints object for a Service.
    pub endpoints: Option<Lookup<DynamicObject>>,
    /// Cluster IngressClasses for an Ingress (`None` when they could not be
    /// listed).
    pub ingress_classes: Option<Vec<DynamicObject>>,
    /// Referenced backend Services keyed by `(namespace, name)`.
    pub services: HashMap<(String, String), Lookup<DynamicObject>>,
    /// Endpoint readiness summaries for referenced Services keyed by
    /// `(namespace, name)`.
    pub service_endpoints: HashMap<(String, String), EndpointSummary>,
    /// Referenced Secrets keyed by `(namespace, name)`.
    pub secrets: HashMap<(String, String), Lookup<DynamicObject>>,
    /// Referenced Gateways keyed by `(namespace, name)` (for HTTPRoute).
    pub gateways: HashMap<(String, String), Lookup<DynamicObject>>,
    /// Target workload referenced by an HPA's `spec.scaleTargetRef`, paired
    /// with its resolved plural (if known) for drill-down navigation.
    pub scale_target: Option<ResolvedLookup>,
    /// Issuer or ClusterIssuer referenced by a cert-manager Certificate, paired
    /// with its resolved plural (if known) for drill-down navigation.
    pub issuer: Option<ResolvedLookup>,
    /// Related cert-manager CertificateRequests.
    pub certificate_requests: Option<Listed>,
    /// Related cert-manager ACME Orders.
    pub orders: Option<Listed>,
    /// Related cert-manager ACME Challenges.
    pub challenges: Option<Listed>,
    /// Referenced External Secrets SecretStores / ClusterSecretStores keyed by
    /// `(kind, namespace, name)` -> `(resolved_plural, Lookup)`.
    pub secret_stores: HashMap<StoreKey, ResolvedLookup>,
}

/// The evidence gathered for one object.
pub struct Evidence<'a> {
    /// Display kind, e.g. `Deployment`.
    pub kind: &'a str,
    /// Lowercased plural, e.g. `deployments`.
    pub plural: &'a str,
    /// The object under investigation.
    pub obj: &'a DynamicObject,
    /// Pods related to the object (a workload's children, or the pod itself).
    pub pods: &'a [DynamicObject],
    /// Whether `pods` was listed. A failed list is not evidence that no pod
    /// exists.
    pub pods_listed: bool,
    /// Other objects the analysis reads: the Jobs a CronJob owns.
    pub related: &'a [DynamicObject],
    /// Whether `related` was listed.
    pub related_listed: bool,
    /// The cluster's StorageClasses, for a PVC. `None` when they could not be
    /// listed, so a missing class is not mistaken for a deleted one.
    pub storage_classes: Option<&'a [DynamicObject]>,
    /// Recent events regarding the object and its pods.
    pub events: &'a [DynamicObject],
    /// Whether events came from the `events.k8s.io` schema (`note`/`series`).
    pub events_v1: bool,
    /// Kind-specific additional evidence for networking, scaling, disruption,
    /// and CRD explainers.
    pub extra: &'a ExtraEvidence,
}

/// Produce the ranked explanation for one object.
pub fn explain(ev: &Evidence) -> Vec<Finding> {
    let name = ev.obj.metadata.name.clone().unwrap_or_default();
    let mut out = Vec::new();
    match ev.plural {
        "deployments" | "statefulsets" | "daemonsets" | "replicasets" => {
            explain_workload(ev, &name, &mut out)
        }
        "pods" => explain_pod(ev, &name, &mut out),
        "jobs" => explain_job(ev, &name, &mut out),
        "cronjobs" => explain_cronjob(ev, &name, &mut out),
        "persistentvolumeclaims" => explain_pvc(ev, &name, &mut out),
        "nodes" => explain_node(ev, &name, &mut out),
        "services" => explain_service(ev, &name, &mut out),
        "ingresses" => explain_ingress(ev, &name, &mut out),
        "httproutes" => explain_httproute(ev, &name, &mut out),
        "horizontalpodautoscalers" => explain_hpa(ev, &name, &mut out),
        "poddisruptionbudgets" => explain_pdb(ev, &name, &mut out),
        "certificates" => explain_certificate(ev, &name, &mut out),
        "externalsecrets" => explain_external_secret(ev, &name, &mut out),
        _ => explain_generic(ev, &name, &mut out),
    }
    append_events(ev, &mut out);
    out
}

// ----- workloads ----------------------------------------------------------

fn explain_workload(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let spec_replicas = ptr_i64(d, "/spec/replicas");
    let ready = ptr_i64(d, "/status/readyReplicas").unwrap_or(0);
    let updated = ptr_i64(d, "/status/updatedReplicas").unwrap_or(0);

    // DaemonSets count differently — desired is scheduled onto matching nodes.
    // Omitted spec.replicas defaults to 1 in the Kubernetes API.
    let (desired, ds) = match ev.plural {
        "daemonsets" => (
            ptr_i64(d, "/status/desiredNumberScheduled").unwrap_or(0),
            true,
        ),
        _ => (spec_replicas.unwrap_or(1), false),
    };
    let ds_ready = ptr_i64(d, "/status/numberReady").unwrap_or(0);
    let ready = if ds { ds_ready } else { ready };
    let available = ptr_i64(
        d,
        if ds {
            "/status/numberAvailable"
        } else {
            "/status/availableReplicas"
        },
    )
    .unwrap_or(0);

    let healthy = ready >= desired && desired > 0
        || (desired == 0 && ptr_i64(d, "/status/replicas").unwrap_or(0) == 0);

    let headline = if healthy {
        format!("{}/{name} is healthy", ev.kind)
    } else if ready == 0 {
        format!("{}/{name} is unavailable", ev.kind)
    } else {
        format!("{}/{name} is degraded", ev.kind)
    };
    out.push(Finding::new(
        0,
        if healthy {
            Level::Good
        } else {
            Level::Critical
        },
        headline,
    ));

    // Rollout summary.
    out.push(Finding::new(0, Level::Heading, "Rollout"));
    if ds {
        out.push(Finding::new(
            1,
            rollout_level(ready, desired),
            format!("desired {desired} · ready {ready} · available {available}"),
        ));
    } else {
        out.push(Finding::new(
            1,
            rollout_level(ready, desired),
            format!(
                "desired {desired} → updated {updated} → ready {ready} (available {available})"
            ),
        ));
    }

    // A generation lag means the controller hasn't observed the latest spec.
    if let (Some(g), Some(og)) = (
        ev.obj.metadata.generation,
        ptr_i64(d, "/status/observedGeneration"),
    ) && g != og
    {
        out.push(Finding::new(
            1,
            Level::Warn,
            format!("spec generation {g} not yet observed (controller at {og})"),
        ));
    }

    // Degraded/stalled conditions with their reasons.
    for cond in conditions(ev.obj) {
        let ty = cstr(cond, "type");
        let status = cstr(cond, "status");
        let reason = cstr(cond, "reason");
        let msg = cstr(cond, "message");
        let bad = match ty {
            // Available=False, or Progressing=False (stalled) are the two that
            // signal trouble; ReplicaFailure=True likewise.
            "Available" => status == "False",
            "Progressing" => status == "False",
            "ReplicaFailure" => status == "True",
            _ => false,
        };
        if bad {
            let level = if reason == "ProgressDeadlineExceeded" || ty == "Available" {
                Level::Critical
            } else {
                Level::Warn
            };
            let detail = join_reason(reason, msg);
            out.push(Finding::new(1, level, format!("{ty}: {detail}")));
        }
    }

    // Blocking pods: the children that aren't ready, worst first.
    push_unready_pods("Blocking objects", ev.pods, None, out);
}

/// List the pods that are not ready, with their problems, under `heading`.
/// `cap` bounds the list for views that can hold hundreds of pods.
fn push_unready_pods(
    heading: &str,
    pods: &[DynamicObject],
    cap: Option<usize>,
    out: &mut Vec<Finding>,
) {
    let mut blockers: Vec<&DynamicObject> = pods.iter().filter(|p| !pod_is_ready(p)).collect();
    blockers.sort_by_key(|p| {
        (
            p.metadata.namespace.clone().unwrap_or_default(),
            p.metadata.name.clone().unwrap_or_default(),
        )
    });
    if blockers.is_empty() {
        return;
    }
    out.push(Finding::new(0, Level::Heading, heading));
    let shown = cap.unwrap_or(usize::MAX);
    for pod in blockers.iter().take(shown) {
        out.push(pod_line(pod));
        for detail in pod_problems(pod) {
            out.push(Finding::new(2, detail.0, detail.1));
        }
    }
    if blockers.len() > shown {
        out.push(Finding::new(
            1,
            Level::Info,
            format!("… and {} more", blockers.len() - shown),
        ));
    }
}

/// `Pod/name  ready/total  status`, pointing at the pod.
fn pod_line(pod: &DynamicObject) -> Finding {
    let pname = pod.metadata.name.clone().unwrap_or_default();
    let (rdy, total) = pod_ready_counts(pod);
    let status = pod_status(pod);
    Finding::new(
        1,
        pod_level(&status),
        format!("Pod/{pname}  {rdy}/{total}  {status}"),
    )
    .with_target(Target {
        plural: "pods".into(),
        namespace: pod.metadata.namespace.clone(),
        name: pname,
    })
}

fn rollout_level(ready: i64, desired: i64) -> Level {
    if ready >= desired {
        Level::Info
    } else if ready == 0 {
        Level::Critical
    } else {
        Level::Warn
    }
}

// ----- pods ----------------------------------------------------------------

fn explain_pod(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let pod = ev.obj;
    let (rdy, total) = pod_ready_counts(pod);
    let status = pod_status(pod);
    let healthy = pod_is_ready(pod);
    out.push(Finding::new(
        0,
        if healthy {
            Level::Good
        } else {
            pod_level(&status)
        },
        if healthy {
            format!("Pod/{name} is healthy ({rdy}/{total} ready)")
        } else {
            format!("Pod/{name} is {status} ({rdy}/{total} ready)")
        },
    ));

    out.push(Finding::new(0, Level::Heading, "Containers"));
    let problems = pod_problems(pod);
    if problems.is_empty() {
        out.push(Finding::new(1, Level::Info, "all containers ready"));
    } else {
        for (level, text) in problems {
            out.push(Finding::new(1, level, text));
        }
    }

    // Scheduling / node placement.
    if let Some(node) = ptr_str(&pod.data, "/spec/nodeName") {
        out.push(Finding::new(0, Level::Heading, "Placement"));
        out.push(Finding::new(1, Level::Info, format!("node {node}")));
    }
}

// ----- jobs and cronjobs ---------------------------------------------------

/// How a Job ended or stands: its level and a short description.
fn job_state(job: &DynamicObject) -> (Level, String) {
    let is_true = |ty: &str| condition(job, ty).filter(|c| cstr(c, "status") == "True");
    if let Some(c) = is_true("Failed").or_else(|| is_true("FailureTarget")) {
        return (
            Level::Critical,
            format!(
                "failed: {}",
                join_reason(cstr(c, "reason"), cstr(c, "message"))
            ),
        );
    }
    if is_true("Complete").is_some() || is_true("SuccessCriteriaMet").is_some() {
        return (Level::Good, "succeeded".into());
    }
    let suspended = job.data.pointer("/spec/suspend").and_then(Value::as_bool) == Some(true);
    if suspended || is_true("Suspended").is_some() {
        return (Level::Warn, "suspended".into());
    }
    (Level::Info, "running".into())
}

fn explain_job(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let active = ptr_i64(d, "/status/active").unwrap_or(0);
    let succeeded = ptr_i64(d, "/status/succeeded").unwrap_or(0);
    let failed = ptr_i64(d, "/status/failed").unwrap_or(0);
    let backoff_limit = ptr_i64(d, "/spec/backoffLimit").unwrap_or(6);
    // Under OnFailure a failing container restarts in place, so the pod
    // stays active and `status.failed` stays put. The Job controller checks
    // the restarts of active pods against backoffLimit separately from the
    // failed pods, so the Job fails when either count reaches it.
    let restarts: i64 = if ptr_str(d, "/spec/template/spec/restartPolicy") == Some("OnFailure") {
        ev.pods
            .iter()
            .filter(|p| !pod_finished(p))
            .flat_map(|p| {
                ["/status/containerStatuses", "/status/initContainerStatuses"]
                    .into_iter()
                    .filter_map(|path| p.data.pointer(path).and_then(Value::as_array))
                    .flatten()
            })
            .filter_map(|cs| cs.get("restartCount").and_then(Value::as_i64))
            .sum()
    } else {
        0
    };
    let retries = failed.max(restarts);
    let (level, state) = job_state(ev.obj);
    let done = matches!(level, Level::Good | Level::Critical);

    let headline = match (level, state.as_str()) {
        (Level::Critical, _) => format!("Job/{name} failed"),
        (Level::Good, _) => format!("Job/{name} completed"),
        (Level::Warn, _) => format!("Job/{name} is suspended"),
        _ if retries > 0 => format!("Job/{name} is retrying after failures"),
        _ => format!("Job/{name} is running"),
    };
    let head_level = if level == Level::Info && retries > 0 {
        Level::Warn
    } else {
        level
    };
    out.push(Finding::new(0, head_level, headline));
    if let Some(reason) = state.strip_prefix("failed: ") {
        out.push(Finding::new(1, Level::Critical, reason));
    }

    out.push(Finding::new(0, Level::Heading, "Progress"));
    let target = match ptr_i64(d, "/spec/completions") {
        Some(c) => format!("succeeded {succeeded}/{c}"),
        None => format!("succeeded {succeeded}"),
    };
    out.push(Finding::new(
        1,
        Level::Info,
        format!("{target} · active {active} · failed {failed}"),
    ));
    if retries > 0 && !done {
        let restarted = if restarts > 0 {
            format!(
                ": {failed} failed pods, {restarts} container restarts in active pods (restartPolicy OnFailure)"
            )
        } else {
            String::new()
        };
        out.push(Finding::new(
            1,
            if retries >= backoff_limit {
                Level::Critical
            } else {
                Level::Warn
            },
            format!("{retries} of {backoff_limit} allowed failures used (backoffLimit){restarted}"),
        ));
    }

    push_unready_pods("Failed or unready pods", ev.pods, None, out);
}

fn explain_cronjob(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let suspended = d.pointer("/spec/suspend").and_then(Value::as_bool) == Some(true);
    let mut jobs: Vec<&DynamicObject> = ev.related.iter().collect();
    // Newest first.
    jobs.sort_by_key(|j| std::cmp::Reverse(j.metadata.creation_timestamp.as_ref().map(|t| t.0)));
    let latest = jobs.first().map(|j| (*j, job_state(j)));

    let (level, headline) = if suspended {
        (Level::Warn, format!("CronJob/{name} is suspended"))
    } else if !ev.related_listed {
        (
            Level::Warn,
            format!("CronJob/{name}: its Jobs could not be listed, so its runs are unknown"),
        )
    } else {
        match &latest {
            Some((_, (Level::Critical, _))) => (
                Level::Critical,
                format!("CronJob/{name}: the last run failed"),
            ),
            Some((_, (Level::Good, _))) => (
                Level::Good,
                format!("CronJob/{name} is healthy (the last run succeeded)"),
            ),
            Some(_) => (Level::Info, format!("CronJob/{name} has a run in progress")),
            None => (Level::Info, format!("CronJob/{name} has no runs on record")),
        }
    };
    out.push(Finding::new(0, level, headline));

    out.push(Finding::new(0, Level::Heading, "Schedule"));
    let schedule = ptr_str(d, "/spec/schedule").unwrap_or("?");
    let zone = ptr_str(d, "/spec/timeZone")
        .map(|z| format!(" ({z})"))
        .unwrap_or_default();
    out.push(Finding::new(
        1,
        Level::Info,
        format!("schedule {schedule}{zone}"),
    ));
    let last_scheduled = ptr_str(d, "/status/lastScheduleTime");
    let last_success = ptr_str(d, "/status/lastSuccessfulTime");
    if let Some(t) = last_scheduled {
        out.push(Finding::new(
            1,
            Level::Info,
            format!("last scheduled {}", short_datetime(t)),
        ));
    }
    match last_success {
        Some(t) => out.push(Finding::new(
            1,
            Level::Info,
            format!("last success {}", short_datetime(t)),
        )),
        None if last_scheduled.is_some() => {
            out.push(Finding::new(1, Level::Warn, "no successful run on record"))
        }
        None => {}
    }
    let active = d
        .pointer("/status/active")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if active > 0 && ptr_str(d, "/spec/concurrencyPolicy") == Some("Forbid") {
        out.push(Finding::new(
            1,
            Level::Warn,
            "concurrencyPolicy Forbid: new runs are skipped while a job is active",
        ));
    }

    if !jobs.is_empty() {
        out.push(Finding::new(0, Level::Heading, "Recent jobs"));
        for job in jobs.iter().take(5) {
            let jname = job.metadata.name.clone().unwrap_or_default();
            let (level, state) = job_state(job);
            let created = job
                .metadata
                .creation_timestamp
                .as_ref()
                .map(|t| format_short_datetime(t.0))
                .unwrap_or_default();
            out.push(
                Finding::new(1, level, format!("Job/{jname}  {created}  {state}")).with_target(
                    Target {
                        plural: "jobs".into(),
                        namespace: job.metadata.namespace.clone(),
                        name: jname,
                    },
                ),
            );
        }
    }
    if let Some((job, _)) = latest {
        let jname = job.metadata.name.as_deref().unwrap_or_default();
        push_unready_pods(&format!("Pods of Job/{jname}"), ev.pods, None, out);
    }
}

// ----- persistent volume claims --------------------------------------------

fn explain_pvc(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let pvc = ev.obj;
    let d = &pvc.data;
    let phase = ptr_str(d, "/status/phase").unwrap_or("Pending");
    let volume = ptr_str(d, "/spec/volumeName").filter(|v| !v.is_empty());
    let modes: Vec<&str> = d
        .pointer("/spec/accessModes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let label = format!("PersistentVolumeClaim/{name}");

    match phase {
        "Bound" => {
            out.push(Finding::new(0, Level::Good, format!("{label} is bound")));
            let capacity = ptr_str(d, "/status/capacity/storage").unwrap_or("?");
            let class = ptr_str(d, "/spec/storageClassName").unwrap_or("-");
            out.push(Finding::new(
                1,
                Level::Info,
                format!(
                    "volume {} · {capacity} · {} · class {class}",
                    volume.unwrap_or("?"),
                    modes.join(",")
                ),
            ));
            let requested = ptr_str(d, "/spec/resources/requests/storage");
            // A volume larger than requested is fine; only a request the
            // volume has not grown to yet is a pending resize.
            let bytes = |q: &str| crate::views::parse_quantity(q);
            if let Some(requested) = requested
                && let (Some(want), Some(have)) = (bytes(requested), bytes(capacity))
                && want > have
            {
                out.push(Finding::new(
                    1,
                    Level::Warn,
                    format!("requested {requested}, capacity is still {capacity}"),
                ));
            }
        }
        "Lost" => {
            out.push(Finding::new(0, Level::Critical, format!("{label} is Lost")));
            out.push(Finding::new(
                1,
                Level::Critical,
                format!(
                    "its PersistentVolume {} no longer exists; the data is not reachable",
                    volume.unwrap_or("?")
                ),
            ));
        }
        _ => {
            out.push(Finding::new(
                0,
                Level::Critical,
                format!("{label} is Pending"),
            ));
            out.push(Finding::new(0, Level::Heading, "Binding"));
            explain_pvc_binding(ev, volume, out);
        }
    }

    // Resize and modification conditions report trouble when True.
    for cond in conditions(pvc) {
        if cstr(cond, "status") == "True" {
            let ty = cstr(cond, "type");
            let detail = join_reason(cstr(cond, "reason"), cstr(cond, "message"));
            out.push(Finding::new(1, Level::Warn, format!("{ty}: {detail}")));
        }
    }

    if pvc.metadata.deletion_timestamp.is_some() && !ev.pods.is_empty() {
        out.push(Finding::new(
            1,
            Level::Warn,
            "being deleted, but held by pvc-protection until no pod uses it",
        ));
    }

    if ev.pods.is_empty() {
        return;
    }
    out.push(Finding::new(0, Level::Heading, "Used by"));
    let only_one_node = modes.contains(&"ReadWriteOnce")
        && !modes.contains(&"ReadWriteMany")
        && !modes.contains(&"ReadOnlyMany");
    // Finished pods keep naming the claim but no longer hold the volume.
    let mut nodes: Vec<&str> = ev
        .pods
        .iter()
        .filter(|p| !pod_finished(p))
        .filter_map(|p| ptr_str(&p.data, "/spec/nodeName"))
        .collect();
    nodes.sort_unstable();
    nodes.dedup();
    if only_one_node && nodes.len() > 1 {
        out.push(Finding::new(
            1,
            Level::Critical,
            format!(
                "ReadWriteOnce claim is used by pods on {} nodes ({}); only one node can attach it",
                nodes.len(),
                nodes.join(", ")
            ),
        ));
    }
    for pod in ev.pods {
        let mut line = pod_line(pod);
        if pod_is_ready(pod) {
            line.level = Level::Info;
        }
        out.push(line);
        if !pod_is_ready(pod) {
            for detail in pod_problems(pod) {
                out.push(Finding::new(2, detail.0, detail.1));
            }
        }
    }
}

/// Why a Pending claim has no volume yet.
fn explain_pvc_binding(ev: &Evidence, volume: Option<&str>, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    if let Some(v) = volume {
        out.push(Finding::new(
            1,
            Level::Warn,
            format!("waiting to bind to PersistentVolume {v}"),
        ));
        return;
    }
    let class = match ptr_str(d, "/spec/storageClassName") {
        Some("") => {
            out.push(Finding::new(
                1,
                Level::Warn,
                "storageClassName is empty, so only a matching pre-created PersistentVolume can bind it",
            ));
            return;
        }
        Some(name) => {
            let found = ev.storage_classes.map(|all| {
                all.iter()
                    .find(|sc| sc.metadata.name.as_deref() == Some(name))
            });
            match found {
                Some(None) => {
                    out.push(Finding::new(
                        1,
                        Level::Critical,
                        format!("StorageClass {name} does not exist"),
                    ));
                    return;
                }
                Some(Some(sc)) => Some(sc),
                None => None,
            }
        }
        None => {
            let default = ev.storage_classes.map(|all| {
                all.iter().find(|sc| {
                    sc.metadata
                        .annotations
                        .as_ref()
                        .and_then(|a| a.get("storageclass.kubernetes.io/is-default-class"))
                        .is_some_and(|v| v == "true")
                })
            });
            match default {
                Some(None) => {
                    out.push(Finding::new(
                        1,
                        Level::Critical,
                        "no storageClassName is set and the cluster has no default StorageClass",
                    ));
                    return;
                }
                Some(Some(sc)) => {
                    let name = sc.metadata.name.as_deref().unwrap_or_default();
                    out.push(Finding::new(
                        1,
                        Level::Info,
                        format!("uses the default StorageClass {name}"),
                    ));
                    Some(sc)
                }
                None => None,
            }
        }
    };

    let Some(class) = class else {
        out.push(Finding::new(
            1,
            Level::Warn,
            "no volume provisioned yet (StorageClasses could not be read; see the events below)",
        ));
        return;
    };
    let provisioner = ptr_str(&class.data, "/provisioner").unwrap_or("?");
    let mode = ptr_str(&class.data, "/volumeBindingMode").unwrap_or("Immediate");
    let selected_node = ev
        .obj
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get("volume.kubernetes.io/selected-node"));
    let scheduled = selected_node.is_some()
        || ev
            .pods
            .iter()
            .any(|p| ptr_str(&p.data, "/spec/nodeName").is_some());
    if mode == "WaitForFirstConsumer" && !scheduled {
        let text = if !ev.pods_listed {
            "binding waits for a pod that uses the claim (WaitForFirstConsumer); pods could not be listed to check for one"
        } else if ev.pods.is_empty() {
            "binding waits for a pod that uses the claim (WaitForFirstConsumer), and no pod does"
        } else {
            "binding waits for the pod that uses it to be scheduled (WaitForFirstConsumer)"
        };
        out.push(Finding::new(1, Level::Warn, text));
    } else {
        out.push(Finding::new(
            1,
            Level::Warn,
            format!("{provisioner} has not provisioned a volume yet; see the events below"),
        ));
    }
    if let Some(node) = selected_node {
        out.push(Finding::new(
            1,
            Level::Info,
            format!("the scheduler picked node {node} for the volume"),
        ));
    }
}

// ----- nodes ---------------------------------------------------------------

fn explain_node(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let node = ev.obj;
    let d = &node.data;
    match condition(node, "Ready") {
        Some(c) => {
            let since = c
                .get("lastTransitionTime")
                .and_then(Value::as_str)
                .map(|t| format!(" since {}", short_datetime(t)))
                .unwrap_or_default();
            let (level, verb) = match cstr(c, "status") {
                "True" => (Level::Good, format!("is Ready{since}")),
                "False" => (Level::Critical, format!("is NotReady{since}")),
                _ => (
                    Level::Warn,
                    format!("readiness is Unknown{since} (the kubelet stopped reporting)"),
                ),
            };
            out.push(Finding::new(0, level, format!("Node/{name} {verb}")));
            if level != Level::Good {
                let detail = join_reason(cstr(c, "reason"), cstr(c, "message"));
                out.push(Finding::new(1, level, detail));
            }
        }
        None => out.push(Finding::new(
            0,
            Level::Warn,
            format!("Node/{name} reports no Ready condition"),
        )),
    }

    // Pressure conditions report a problem when True, others when False.
    // Unknown is a warning either way.
    for cond in conditions(node) {
        let ty = cstr(cond, "type");
        if ty == "Ready" {
            continue;
        }
        let status = cstr(cond, "status");
        let pressure = matches!(
            ty,
            "MemoryPressure" | "DiskPressure" | "PIDPressure" | "NetworkUnavailable"
        );
        if status == "Unknown" || status == if pressure { "True" } else { "False" } {
            let detail = join_reason(cstr(cond, "reason"), cstr(cond, "message"));
            out.push(Finding::new(1, Level::Warn, format!("{ty}: {detail}")));
        }
    }

    let cordoned = d.pointer("/spec/unschedulable").and_then(Value::as_bool) == Some(true);
    let taints: Vec<&Value> = d
        .pointer("/spec/taints")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    if cordoned || !taints.is_empty() {
        out.push(Finding::new(0, Level::Heading, "Scheduling"));
    }
    if cordoned {
        out.push(Finding::new(
            1,
            Level::Warn,
            "cordoned: new pods are not scheduled here",
        ));
    }
    for taint in taints {
        let key = cstr(taint, "key");
        // The cordon taint repeats the line above.
        if cordoned && key == "node.kubernetes.io/unschedulable" {
            continue;
        }
        let value = cstr(taint, "value");
        let effect = cstr(taint, "effect");
        let text = if value.is_empty() {
            format!("taint {key}:{effect}")
        } else {
            format!("taint {key}={value}:{effect}")
        };
        // Taints the node controller sets mirror a problem with the node.
        let level = if key.starts_with("node.kubernetes.io/") && effect != "PreferNoSchedule" {
            Level::Warn
        } else {
            Level::Info
        };
        out.push(Finding::new(1, level, text));
    }

    let running = ev.pods.iter().filter(|p| !pod_finished(p)).count();
    if let Some(allocatable) = ptr_str(d, "/status/allocatable/pods")
        .and_then(|p| p.parse::<usize>().ok())
        .filter(|_| ev.pods_listed)
    {
        out.push(Finding::new(0, Level::Heading, "Capacity"));
        out.push(Finding::new(
            1,
            if running >= allocatable {
                Level::Critical
            } else {
                Level::Info
            },
            if running >= allocatable {
                format!("pod capacity is full ({running}/{allocatable} pods)")
            } else {
                format!("{running}/{allocatable} pods")
            },
        ));
    }

    let unhealthy: Vec<DynamicObject> = ev
        .pods
        .iter()
        .filter(|p| ptr_str(&p.data, "/status/phase") != Some("Succeeded"))
        .cloned()
        .collect();
    push_unready_pods("Unhealthy pods on this node", &unhealthy, Some(10), out);
}

// ----- shared reference extractors & endpoint/TLS helpers -----------------

const MAX_TLS_CERT_B64_BYTES: usize = 256 * 1024;
const CERT_EXPIRY_WARN_SECS: i64 = 7 * 24 * 60 * 60;
const MAX_PODS_SHOWN: usize = 10;
const MAX_CRS_SHOWN: usize = 3;
const MAX_ORDERS_SHOWN: usize = 5;
const MAX_CHALLENGES_SHOWN: usize = 10;

/// One backend Service referenced by an Ingress rule or defaultBackend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IngressBackendRef {
    pub service_name: String,
    pub port_number: Option<i64>,
    pub port_name: Option<String>,
}

/// One parent reference on a Gateway API HTTPRoute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpRouteParentRef {
    pub group: String,
    pub kind: String,
    pub namespace: String,
    pub name: String,
    pub section_name: Option<String>,
}

/// One backend reference on a Gateway API HTTPRoute rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpRouteBackendRef {
    pub group: String,
    pub kind: String,
    pub namespace: String,
    pub name: String,
    pub port: Option<i64>,
}

/// Target workload referenced by a HorizontalPodAutoscaler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScaleTargetRef {
    pub api_version: String,
    pub group: String,
    pub kind: String,
    pub name: String,
}

/// Issuer referenced by a cert-manager Certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IssuerRef {
    pub group: String,
    pub kind: String,
    pub name: String,
}

/// SecretStore or ClusterSecretStore referenced by an ExternalSecret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SecretStoreRef {
    pub kind: String,
    pub name: String,
}

fn push_ingress_backend(backend: &Value, out: &mut Vec<IngressBackendRef>) {
    if let Some(svc) = backend.get("service").and_then(Value::as_object) {
        if let Some(name) = svc
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let port = svc.get("port");
            let port_number = port.and_then(|p| p.get("number")).and_then(Value::as_i64);
            let port_name = port
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from);
            out.push(IngressBackendRef {
                service_name: name.to_string(),
                port_number,
                port_name,
            });
        }
        return;
    }
    // Legacy networking.k8s.io/v1beta1 / extensions/v1beta1 fields.
    if let Some(name) = backend
        .get("serviceName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let port = backend.get("servicePort");
        let port_number = port.and_then(Value::as_i64);
        let port_name = port
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        out.push(IngressBackendRef {
            service_name: name.to_string(),
            port_number,
            port_name,
        });
    }
}

pub(crate) fn ingress_backend_refs(obj: &DynamicObject) -> Vec<IngressBackendRef> {
    let mut out = Vec::new();
    if let Some(def) = obj
        .data
        .pointer("/spec/defaultBackend")
        .or_else(|| obj.data.pointer("/spec/backend"))
    {
        push_ingress_backend(def, &mut out);
    }
    if let Some(rules) = obj.data.pointer("/spec/rules").and_then(Value::as_array) {
        for rule in rules {
            if let Some(paths) = rule.pointer("/http/paths").and_then(Value::as_array) {
                for path in paths {
                    if let Some(backend) = path.get("backend") {
                        push_ingress_backend(backend, &mut out);
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn ingress_tls_secrets(obj: &DynamicObject) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(tls) = obj.data.pointer("/spec/tls").and_then(Value::as_array) {
        for entry in tls {
            if let Some(name) = entry
                .get("secretName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                && seen.insert(name)
            {
                out.push(name.to_string());
            }
        }
    }
    out
}

pub(crate) fn httproute_parent_refs(obj: &DynamicObject) -> Vec<HttpRouteParentRef> {
    let route_ns = obj.metadata.namespace.as_deref().unwrap_or_default();
    let mut out = Vec::new();
    if let Some(refs) = obj
        .data
        .pointer("/spec/parentRefs")
        .and_then(Value::as_array)
    {
        for pref in refs {
            let Some(name) = pref
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let group = pref
                .get("group")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("gateway.networking.k8s.io")
                .to_string();
            let kind = pref
                .get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Gateway")
                .to_string();
            let namespace = pref
                .get("namespace")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(route_ns)
                .to_string();
            let section_name = pref
                .get("sectionName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from);
            out.push(HttpRouteParentRef {
                group,
                kind,
                namespace,
                name: name.to_string(),
                section_name,
            });
        }
    }
    out
}

pub(crate) fn httproute_backend_refs(obj: &DynamicObject) -> Vec<HttpRouteBackendRef> {
    let route_ns = obj.metadata.namespace.as_deref().unwrap_or_default();
    let mut out = Vec::new();
    if let Some(rules) = obj.data.pointer("/spec/rules").and_then(Value::as_array) {
        for rule in rules {
            if let Some(backends) = rule.get("backendRefs").and_then(Value::as_array) {
                for b in backends {
                    let Some(name) = b
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let group = b
                        .get("group")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let kind = b
                        .get("kind")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Service")
                        .to_string();
                    let namespace = b
                        .get("namespace")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(route_ns)
                        .to_string();
                    let port = b.get("port").and_then(Value::as_i64);
                    out.push(HttpRouteBackendRef {
                        group,
                        kind,
                        namespace,
                        name: name.to_string(),
                        port,
                    });
                }
            }
        }
    }
    out
}

pub(crate) fn hpa_scale_target_ref(obj: &DynamicObject) -> Option<ScaleTargetRef> {
    let tref = obj.data.pointer("/spec/scaleTargetRef")?;
    let kind = tref
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let name = tref
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let api_version = tref
        .get("apiVersion")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let group = api_version
        .split_once('/')
        .map_or("", |(g, _)| g)
        .to_string();
    Some(ScaleTargetRef {
        api_version: api_version.to_string(),
        group,
        kind: kind.to_string(),
        name: name.to_string(),
    })
}

pub(crate) fn cert_issuer_ref(obj: &DynamicObject) -> Option<IssuerRef> {
    let iref = obj.data.pointer("/spec/issuerRef")?;
    let name = iref
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let kind = iref
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Issuer");
    let group = iref
        .get("group")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("cert-manager.io");
    Some(IssuerRef {
        group: group.to_string(),
        kind: kind.to_string(),
        name: name.to_string(),
    })
}

pub(crate) fn external_secret_store_refs(obj: &DynamicObject) -> Vec<SecretStoreRef> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push_ref = |v: &Value| {
        let Some(name) = v
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let kind = v
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("SecretStore");
        let key = (kind.to_string(), name.to_string());
        if seen.insert(key.clone()) {
            out.push(SecretStoreRef {
                kind: key.0,
                name: key.1,
            });
        }
    };
    if let Some(sref) = obj.data.pointer("/spec/secretStoreRef") {
        push_ref(sref);
    }
    for path in ["/spec/data", "/spec/dataFrom"] {
        if let Some(arr) = obj.data.pointer(path).and_then(Value::as_array) {
            for item in arr {
                if let Some(sref) = item.pointer("/sourceRef/storeRef") {
                    push_ref(sref);
                }
            }
        }
    }
    out
}

pub(crate) fn external_secret_target_name(obj: &DynamicObject) -> Option<String> {
    ptr_str(&obj.data, "/spec/target/name")
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| obj.metadata.name.clone().filter(|s| !s.is_empty()))
}

fn count_endpoint_slices(slices: &[DynamicObject]) -> (usize, usize) {
    let mut ready_addrs = HashSet::new();
    let mut unready_addrs = HashSet::new();
    for slice in slices {
        let Some(endpoints) = slice.data.get("endpoints").and_then(Value::as_array) else {
            continue;
        };
        for ep in endpoints {
            let cond = ep.get("conditions");
            let ready_flag = cond
                .and_then(|c| c.get("ready"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let terminating = cond
                .and_then(|c| c.get("terminating"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let is_ready = ready_flag && !terminating;
            if let Some(addrs) = ep.get("addresses").and_then(Value::as_array) {
                for addr in addrs.iter().filter_map(Value::as_str) {
                    if is_ready {
                        ready_addrs.insert(addr);
                    } else {
                        unready_addrs.insert(addr);
                    }
                }
            }
        }
    }
    unready_addrs.retain(|a| !ready_addrs.contains(a));
    (ready_addrs.len(), unready_addrs.len())
}

fn count_endpoints_v1(ep: &DynamicObject) -> (usize, usize) {
    let mut ready_addrs = HashSet::new();
    let mut unready_addrs = HashSet::new();
    if let Some(subsets) = ep.data.get("subsets").and_then(Value::as_array) {
        for subset in subsets {
            if let Some(addrs) = subset.get("addresses").and_then(Value::as_array) {
                for a in addrs {
                    if let Some(ip) = a.get("ip").and_then(Value::as_str) {
                        ready_addrs.insert(ip);
                    }
                }
            }
            if let Some(addrs) = subset.get("notReadyAddresses").and_then(Value::as_array) {
                for a in addrs {
                    if let Some(ip) = a.get("ip").and_then(Value::as_str) {
                        unready_addrs.insert(ip);
                    }
                }
            }
        }
    }
    unready_addrs.retain(|a| !ready_addrs.contains(a));
    (ready_addrs.len(), unready_addrs.len())
}

/// Summarize endpoint readiness from EndpointSlices (preferred) and core v1
/// Endpoints (fallback), preserving RBAC / read failures honestly.
pub(crate) fn summarize_endpoints(
    slices: Option<&Listed>,
    endpoints: Option<&Lookup<DynamicObject>>,
) -> EndpointSummary {
    match slices {
        Some(Listed::Items(items)) if !items.is_empty() => {
            let (ready, unready) = count_endpoint_slices(items);
            EndpointSummary::Counts { ready, unready }
        }
        Some(Listed::Items(_)) => match endpoints {
            Some(Lookup::Found(ep)) => {
                let (ready, unready) = count_endpoints_v1(ep);
                EndpointSummary::Counts { ready, unready }
            }
            _ => EndpointSummary::Counts {
                ready: 0,
                unready: 0,
            },
        },
        Some(Listed::Unavailable(err)) => match endpoints {
            Some(Lookup::Found(ep)) => {
                let (ready, unready) = count_endpoints_v1(ep);
                EndpointSummary::Counts { ready, unready }
            }
            Some(Lookup::NotFound) => EndpointSummary::Counts {
                ready: 0,
                unready: 0,
            },
            Some(Lookup::Unknown(ep_err)) => {
                EndpointSummary::Unknown(format!("EndpointSlices: {err}; Endpoints: {ep_err}"))
            }
            None => EndpointSummary::Unknown(err.clone()),
        },
        None => match endpoints {
            Some(Lookup::Found(ep)) => {
                let (ready, unready) = count_endpoints_v1(ep);
                EndpointSummary::Counts { ready, unready }
            }
            Some(Lookup::NotFound) => EndpointSummary::Counts {
                ready: 0,
                unready: 0,
            },
            Some(Lookup::Unknown(err)) => EndpointSummary::Unknown(err.clone()),
            None => EndpointSummary::Unknown("endpoints were not checked".into()),
        },
    }
}

fn load_balancer_addresses(obj: &DynamicObject) -> Vec<String> {
    obj.data
        .pointer("/status/loadBalancer/ingress")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    item.get("ip")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            item.get("hostname")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                        })
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn service_exposes_port(
    svc: &DynamicObject,
    port_number: Option<i64>,
    port_name: Option<&str>,
) -> bool {
    let Some(ports) = svc.data.pointer("/spec/ports").and_then(Value::as_array) else {
        return false;
    };
    ports.iter().any(|p| {
        if let Some(num) = port_number {
            p.get("port").and_then(Value::as_i64) == Some(num)
        } else if let Some(name) = port_name {
            p.get("name").and_then(Value::as_str) == Some(name)
        } else {
            true
        }
    })
}

fn check_tls_secret(
    sec: &DynamicObject,
    label: &str,
    now: Timestamp,
    check_x509: bool,
    target: Target,
) -> Vec<Finding> {
    let data = sec.data.get("data").and_then(Value::as_object);
    let crt = data
        .and_then(|m| m.get("tls.crt"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let key = data
        .and_then(|m| m.get("tls.key"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let mut missing = Vec::new();
    if crt.is_none() {
        missing.push("tls.crt");
    }
    if key.is_none() {
        missing.push("tls.key");
    }
    if !missing.is_empty() {
        return vec![
            Finding::new(
                1,
                Level::Critical,
                format!("{label} is missing {}", missing.join(" and ")),
            )
            .with_target(target),
        ];
    }

    let key_b64 = key.unwrap();
    if key_b64.len() <= MAX_TLS_CERT_B64_BYTES && BASE64.decode(key_b64).is_err() {
        return vec![
            Finding::new(1, Level::Critical, format!("{label} has invalid tls.key"))
                .with_target(target),
        ];
    }

    let crt_b64 = crt.unwrap();
    if crt_b64.len() > MAX_TLS_CERT_B64_BYTES {
        return vec![
            Finding::new(
                1,
                Level::Info,
                format!("{label} is present (tls.crt, tls.key)"),
            )
            .with_target(target),
        ];
    }
    let Ok(crt_bytes) = BASE64.decode(crt_b64) else {
        return vec![
            Finding::new(1, Level::Critical, format!("{label} has invalid tls.crt"))
                .with_target(target),
        ];
    };

    if !check_x509 {
        return vec![
            Finding::new(
                1,
                Level::Info,
                format!("{label} is present (tls.crt, tls.key)"),
            )
            .with_target(target),
        ];
    }

    let Ok(der) = CertificateDer::from_pem_slice(&crt_bytes) else {
        return vec![
            Finding::new(
                1,
                Level::Warn,
                format!("{label} tls.crt is not a valid PEM X.509 certificate"),
            )
            .with_target(target),
        ];
    };
    let Ok((_, cert)) = X509Certificate::from_der(der.as_ref()) else {
        return vec![
            Finding::new(
                1,
                Level::Warn,
                format!("{label} tls.crt could not be parsed as X.509"),
            )
            .with_target(target),
        ];
    };
    let not_after_secs = cert.validity().not_after.timestamp();
    let not_after_str = Timestamp::from_second(not_after_secs)
        .map(format_short_datetime)
        .unwrap_or_else(|_| not_after_secs.to_string());
    let remaining = not_after_secs - now.as_second();
    if remaining <= 0 {
        vec![
            Finding::new(
                1,
                Level::Critical,
                format!("{label} certificate expired at {not_after_str}"),
            )
            .with_target(target),
        ]
    } else if remaining <= CERT_EXPIRY_WARN_SECS {
        vec![
            Finding::new(
                1,
                Level::Warn,
                format!(
                    "{label} certificate expires at {not_after_str} ({})",
                    format_remaining(remaining)
                ),
            )
            .with_target(target),
        ]
    } else {
        vec![
            Finding::new(
                1,
                Level::Info,
                format!("{label} is valid until {not_after_str}"),
            )
            .with_target(target),
        ]
    }
}

fn format_remaining(secs: i64) -> String {
    if secs < 3600 {
        format!("in {}m", (secs / 60).max(1))
    } else if secs < 86_400 {
        format!("in {}h", secs / 3600)
    } else {
        format!("in {}d", secs / 86_400)
    }
}

fn owned_by_uid(obj: &DynamicObject, uid: &str) -> bool {
    obj.metadata
        .owner_references
        .iter()
        .flatten()
        .any(|r| r.uid == uid)
}

fn worst_level(findings: &[Finding]) -> Level {
    if findings.iter().any(|f| f.level == Level::Critical) {
        Level::Critical
    } else if findings.iter().any(|f| f.level == Level::Warn) {
        Level::Warn
    } else {
        Level::Good
    }
}

type PortRef = (Option<i64>, Option<String>);

fn check_backend_service(
    ev: &Evidence,
    svc_ns: &str,
    svc_name: &str,
    ports: &[PortRef],
    display_ns: bool,
    out: &mut Vec<Finding>,
) {
    let key = (svc_ns.to_string(), svc_name.to_string());
    let label = if display_ns && !svc_ns.is_empty() {
        format!("Service/{svc_ns}/{svc_name}")
    } else {
        format!("Service/{svc_name}")
    };
    let target = Target {
        plural: "services".into(),
        namespace: (!svc_ns.is_empty()).then(|| svc_ns.to_string()),
        name: svc_name.to_string(),
    };
    match ev.extra.services.get(&key) {
        Some(Lookup::NotFound) => {
            out.push(
                Finding::new(1, Level::Critical, format!("{label} does not exist"))
                    .with_target(target),
            );
        }
        Some(Lookup::Unknown(err)) => {
            out.push(
                Finding::new(1, Level::Warn, format!("{label} could not be read ({err})"))
                    .with_target(target),
            );
        }
        None => {
            out.push(
                Finding::new(1, Level::Warn, format!("{label} was not checked"))
                    .with_target(target),
            );
        }
        Some(Lookup::Found(svc)) => {
            let svc_type = ptr_str(&svc.data, "/spec/type").unwrap_or("ClusterIP");
            if svc_type == "ExternalName" {
                let host = ptr_str(&svc.data, "/spec/externalName").unwrap_or("?");
                out.push(
                    Finding::new(1, Level::Info, format!("{label} (ExternalName → {host})"))
                        .with_target(target.clone()),
                );
            } else {
                match ev.extra.service_endpoints.get(&key) {
                    Some(EndpointSummary::Counts {
                        ready: 0,
                        unready: 0,
                    }) => {
                        out.push(
                            Finding::new(
                                1,
                                Level::Critical,
                                format!("{label} has 0 ready endpoints"),
                            )
                            .with_target(target.clone()),
                        );
                    }
                    Some(EndpointSummary::Counts { ready: 0, unready }) => {
                        out.push(
                            Finding::new(
                                1,
                                Level::Critical,
                                format!("{label} has 0 ready endpoints ({unready} not ready)"),
                            )
                            .with_target(target.clone()),
                        );
                    }
                    Some(EndpointSummary::Counts { ready, unready }) if *unready > 0 => {
                        out.push(
                            Finding::new(
                                1,
                                Level::Warn,
                                format!("{label}  {ready} ready · {unready} not ready endpoints"),
                            )
                            .with_target(target.clone()),
                        );
                    }
                    Some(EndpointSummary::Counts { ready, .. }) => {
                        out.push(
                            Finding::new(
                                1,
                                Level::Info,
                                format!("{label}  {ready} ready endpoints"),
                            )
                            .with_target(target.clone()),
                        );
                    }
                    Some(EndpointSummary::Unknown(err)) => {
                        out.push(
                            Finding::new(
                                1,
                                Level::Warn,
                                format!("{label} endpoints could not be read ({err})"),
                            )
                            .with_target(target.clone()),
                        );
                    }
                    None => {
                        out.push(
                            Finding::new(
                                1,
                                Level::Warn,
                                format!("{label} endpoints were not checked"),
                            )
                            .with_target(target.clone()),
                        );
                    }
                }
            }
            for (port_num, port_name) in ports {
                if (port_num.is_some() || port_name.is_some())
                    && !service_exposes_port(svc, *port_num, port_name.as_deref())
                {
                    let desc = match (port_num, port_name) {
                        (Some(n), _) => n.to_string(),
                        (None, Some(name)) => format!("\"{name}\""),
                        (None, None) => "?".into(),
                    };
                    out.push(Finding::new(
                        2,
                        Level::Critical,
                        format!("does not expose port {desc}"),
                    ));
                }
            }
        }
    }
}

// ----- services ------------------------------------------------------------

fn explain_service(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let svc_type = ptr_str(d, "/spec/type").unwrap_or("ClusterIP");
    let headless = ptr_str(d, "/spec/clusterIP") == Some("None");

    if svc_type == "ExternalName" {
        match ptr_str(d, "/spec/externalName").filter(|s| !s.is_empty()) {
            Some(host) => {
                out.push(Finding::new(
                    0,
                    Level::Good,
                    format!("Service/{name} is an ExternalName service"),
                ));
                out.push(Finding::new(0, Level::Heading, "Routing"));
                out.push(Finding::new(
                    1,
                    Level::Info,
                    format!("ExternalName → {host} (DNS CNAME; no endpoints or pod selector)"),
                ));
            }
            None => {
                out.push(Finding::new(
                    0,
                    Level::Critical,
                    format!("Service/{name} has no externalName configured"),
                ));
            }
        }
        return;
    }

    let mut body = Vec::new();
    body.push(Finding::new(0, Level::Heading, "Routing"));
    let type_desc = if headless {
        format!("type {svc_type} (headless)")
    } else {
        format!("type {svc_type}")
    };
    body.push(Finding::new(1, Level::Info, type_desc));

    if svc_type == "LoadBalancer" {
        let addrs = load_balancer_addresses(ev.obj);
        if addrs.is_empty() {
            body.push(Finding::new(
                1,
                Level::Warn,
                "LoadBalancer has no ingress IP or hostname assigned yet",
            ));
        } else {
            body.push(Finding::new(
                1,
                Level::Info,
                format!("load balancer {}", addrs.join(", ")),
            ));
        }
    }

    // Selector vs matching pods.
    let selector_pairs: Vec<(String, String)> = d
        .pointer("/spec/selector")
        .and_then(Value::as_object)
        .map(|m| {
            let mut pairs: Vec<(String, String)> = m
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect();
            pairs.sort();
            pairs
        })
        .unwrap_or_default();

    if selector_pairs.is_empty() {
        body.push(Finding::new(
            1,
            Level::Info,
            "no spec.selector (endpoints are managed manually)",
        ));
    } else {
        let sel_text = selector_pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",");
        if !ev.pods_listed {
            body.push(Finding::new(
                1,
                Level::Warn,
                format!("matching pods for selector {sel_text} could not be listed"),
            ));
        } else if ev.pods.is_empty() {
            body.push(Finding::new(
                1,
                Level::Critical,
                format!("selector {sel_text} matches 0 pods"),
            ));
        } else {
            let ready_pods = ev.pods.iter().filter(|p| pod_is_ready(p)).count();
            let lvl = if ready_pods == 0 {
                Level::Critical
            } else if ready_pods < ev.pods.len() {
                Level::Warn
            } else {
                Level::Info
            };
            body.push(Finding::new(
                1,
                lvl,
                format!(
                    "selector {sel_text} matches {} pods ({ready_pods} ready)",
                    ev.pods.len()
                ),
            ));
        }
    }

    // Endpoints / EndpointSlices summary.
    let ep_summary = summarize_endpoints(
        ev.extra.endpoint_slices.as_ref(),
        ev.extra.endpoints.as_ref(),
    );
    match &ep_summary {
        EndpointSummary::Counts {
            ready: 0,
            unready: 0,
        } => {
            body.push(Finding::new(
                1,
                Level::Critical,
                "0 ready endpoints (no backends)",
            ));
        }
        EndpointSummary::Counts { ready: 0, unready } => {
            body.push(Finding::new(
                1,
                Level::Critical,
                format!("0 ready endpoints ({unready} not ready)"),
            ));
        }
        EndpointSummary::Counts { ready, unready } if *unready > 0 => {
            body.push(Finding::new(
                1,
                Level::Warn,
                format!("{ready} ready endpoints · {unready} not ready"),
            ));
        }
        EndpointSummary::Counts { ready, .. } => {
            body.push(Finding::new(
                1,
                Level::Info,
                format!("{ready} ready endpoints"),
            ));
        }
        EndpointSummary::Unknown(err) => {
            body.push(Finding::new(
                1,
                Level::Warn,
                format!("endpoints could not be read ({err})"),
            ));
        }
    }

    // targetPort checks against matching pods' declared container ports.
    if ev.pods_listed && !ev.pods.is_empty() {
        check_service_target_ports(ev.obj, ev.pods, &mut body);
    }

    // Drillable pods: unready pods first with container problems; otherwise
    // matching ready pods so the user can drill straight to them.
    let unready_count = ev.pods.iter().filter(|p| !pod_is_ready(p)).count();
    if unready_count > 0 {
        push_unready_pods(
            "Unready matching pods",
            ev.pods,
            Some(MAX_PODS_SHOWN),
            &mut body,
        );
    } else if ev.pods_listed && !ev.pods.is_empty() {
        body.push(Finding::new(0, Level::Heading, "Backing pods"));
        let mut sorted: Vec<&DynamicObject> = ev.pods.iter().collect();
        sorted.sort_by_key(|p| p.metadata.name.as_deref().unwrap_or_default());
        for pod in sorted.iter().take(MAX_PODS_SHOWN) {
            let mut line = pod_line(pod);
            line.level = Level::Info;
            body.push(line);
        }
        if sorted.len() > MAX_PODS_SHOWN {
            body.push(Finding::new(
                1,
                Level::Info,
                format!("… and {} more", sorted.len() - MAX_PODS_SHOWN),
            ));
        }
    }

    let level = worst_level(&body);
    let headline = match level {
        Level::Good => match ep_summary {
            EndpointSummary::Counts { ready, .. } => {
                format!("Service/{name} is healthy ({ready} ready endpoints)")
            }
            EndpointSummary::Unknown(_) => format!("Service/{name} is healthy"),
        },
        Level::Critical => match ep_summary {
            EndpointSummary::Counts { ready: 0, .. } => {
                format!("Service/{name} has no ready endpoints")
            }
            _ => format!("Service/{name} has routing errors"),
        },
        _ => format!("Service/{name} is degraded"),
    };
    out.push(Finding::new(0, level, headline));
    out.extend(body);
}

struct ContainerPortDecl<'a> {
    port: i64,
    name: Option<&'a str>,
    protocol: &'a str,
}

fn collect_container_ports<'a>(c: &'a Value, ports: &mut Vec<ContainerPortDecl<'a>>) {
    if let Some(arr) = c.get("ports").and_then(Value::as_array) {
        for p in arr {
            let Some(port) = p.get("containerPort").and_then(Value::as_i64) else {
                continue;
            };
            let name = p
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let protocol = p
                .get("protocol")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("TCP");
            ports.push(ContainerPortDecl {
                port,
                name,
                protocol,
            });
        }
    }
}

fn pod_declared_ports(pod: &DynamicObject) -> Vec<ContainerPortDecl<'_>> {
    let mut ports = Vec::new();
    if let Some(containers) = pod
        .data
        .pointer("/spec/containers")
        .and_then(Value::as_array)
    {
        for c in containers {
            collect_container_ports(c, &mut ports);
        }
    }
    if let Some(inits) = pod
        .data
        .pointer("/spec/initContainers")
        .and_then(Value::as_array)
    {
        for c in inits {
            if c.get("restartPolicy").and_then(Value::as_str) == Some("Always") {
                collect_container_ports(c, &mut ports);
            }
        }
    }
    ports
}

fn check_service_target_ports(svc: &DynamicObject, pods: &[DynamicObject], out: &mut Vec<Finding>) {
    let Some(svc_ports) = svc.data.pointer("/spec/ports").and_then(Value::as_array) else {
        return;
    };
    let active: Vec<&DynamicObject> = pods.iter().filter(|p| !pod_finished(p)).collect();
    let inspected: Vec<&DynamicObject> = if active.is_empty() {
        pods.iter().collect()
    } else {
        active
    };
    if inspected.is_empty() {
        return;
    }
    let pod_ports: Vec<Vec<ContainerPortDecl<'_>>> =
        inspected.iter().map(|p| pod_declared_ports(p)).collect();

    for sp in svc_ports {
        let Some(svc_port) = sp.get("port").and_then(Value::as_i64) else {
            continue;
        };
        let svc_proto = sp
            .get("protocol")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("TCP");

        match sp.get("targetPort") {
            Some(Value::String(tp_name)) if !tp_name.is_empty() => {
                let matched = pod_ports
                    .iter()
                    .filter(|decl| {
                        decl.iter().any(|cp| {
                            cp.name == Some(tp_name.as_str())
                                && cp.protocol.eq_ignore_ascii_case(svc_proto)
                        })
                    })
                    .count();
                if matched == 0 {
                    out.push(Finding::new(
                        1,
                        Level::Critical,
                        format!(
                            "port {svc_port}/{svc_proto} targetPort \"{tp_name}\" does not match any container port name on matching pods"
                        ),
                    ));
                } else if matched < inspected.len() {
                    out.push(Finding::new(
                        1,
                        Level::Warn,
                        format!(
                            "port {svc_port}/{svc_proto} targetPort \"{tp_name}\" is missing on {}/{} matching pods",
                            inspected.len() - matched,
                            inspected.len()
                        ),
                    ));
                }
            }
            tp_val => {
                let tp_num = tp_val.and_then(Value::as_i64).unwrap_or(svc_port);
                let with_ports: Vec<&Vec<ContainerPortDecl<'_>>> =
                    pod_ports.iter().filter(|d| !d.is_empty()).collect();
                if with_ports.is_empty() {
                    continue;
                }
                let matched = with_ports
                    .iter()
                    .filter(|decl| {
                        decl.iter().any(|cp| {
                            cp.port == tp_num && cp.protocol.eq_ignore_ascii_case(svc_proto)
                        })
                    })
                    .count();
                if matched == 0 {
                    let mut declared: Vec<String> = with_ports
                        .iter()
                        .flat_map(|decl| {
                            decl.iter().map(|cp| format!("{}/{}", cp.port, cp.protocol))
                        })
                        .collect();
                    declared.sort();
                    declared.dedup();
                    declared.truncate(6);
                    out.push(Finding::new(
                        1,
                        Level::Warn,
                        format!(
                            "port {svc_port}/{svc_proto} targetPort {tp_num} does not match any declared containerPort ({}) on matching pods",
                            declared.join(", ")
                        ),
                    ));
                } else if matched < with_ports.len() {
                    out.push(Finding::new(
                        1,
                        Level::Warn,
                        format!(
                            "port {svc_port}/{svc_proto} targetPort {tp_num} does not match declared containerPorts on {}/{} matching pods",
                            with_ports.len() - matched,
                            with_ports.len()
                        ),
                    ));
                }
            }
        }
    }
}

// ----- ingresses -----------------------------------------------------------

fn explain_ingress(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let ns = ev.obj.metadata.namespace.as_deref().unwrap_or_default();
    let now = ev.extra.now.unwrap_or_else(Timestamp::now);
    let mut body = Vec::new();

    // Class & load balancer address.
    body.push(Finding::new(0, Level::Heading, "Ingress"));
    let class_name = ptr_str(d, "/spec/ingressClassName")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ev.obj
                .metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get("kubernetes.io/ingress.class"))
                .map(String::as_str)
                .filter(|s| !s.is_empty())
        });

    match (class_name, ev.extra.ingress_classes.as_deref()) {
        (Some(cls), Some(classes)) => {
            if let Some(found) = classes
                .iter()
                .find(|c| c.metadata.name.as_deref() == Some(cls))
            {
                let controller = ptr_str(&found.data, "/spec/controller").unwrap_or("?");
                body.push(
                    Finding::new(
                        1,
                        Level::Info,
                        format!("IngressClass/{cls} (controller {controller})"),
                    )
                    .with_target(Target {
                        plural: "ingressclasses".into(),
                        namespace: None,
                        name: cls.to_string(),
                    }),
                );
            } else {
                body.push(Finding::new(
                    1,
                    Level::Critical,
                    format!("IngressClass {cls} does not exist"),
                ));
            }
        }
        (Some(cls), None) => {
            body.push(Finding::new(
                1,
                Level::Warn,
                format!(
                    "IngressClass {cls} could not be verified (IngressClasses could not be listed)"
                ),
            ));
        }
        (None, Some(classes)) => {
            let default = classes.iter().find(|c| {
                c.metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get("ingressclass.kubernetes.io/is-default-class"))
                    .is_some_and(|v| v == "true")
            });
            match default {
                Some(def) => {
                    let dname = def.metadata.name.clone().unwrap_or_default();
                    body.push(
                        Finding::new(1, Level::Info, format!("uses default IngressClass/{dname}"))
                            .with_target(Target {
                                plural: "ingressclasses".into(),
                                namespace: None,
                                name: dname,
                            }),
                    );
                }
                None => {
                    body.push(Finding::new(
                        1,
                        Level::Warn,
                        "no ingressClassName is set and the cluster has no default IngressClass",
                    ));
                }
            }
        }
        (None, None) => {
            body.push(Finding::new(
                1,
                Level::Warn,
                "no ingressClassName is set (IngressClasses could not be listed to check for a default)",
            ));
        }
    }

    let addrs = load_balancer_addresses(ev.obj);
    if addrs.is_empty() {
        body.push(Finding::new(
            1,
            Level::Warn,
            "no load balancer address assigned yet",
        ));
    } else {
        body.push(Finding::new(
            1,
            Level::Info,
            format!("address {}", addrs.join(", ")),
        ));
    }

    // Backend Services.
    let backends = ingress_backend_refs(ev.obj);
    body.push(Finding::new(0, Level::Heading, "Backends"));
    if backends.is_empty() {
        body.push(Finding::new(
            1,
            Level::Warn,
            "no backend Services configured",
        ));
    } else {
        let mut order: Vec<String> = Vec::new();
        let mut by_svc: HashMap<String, Vec<PortRef>> = HashMap::new();
        for b in backends {
            if !by_svc.contains_key(&b.service_name) {
                order.push(b.service_name.clone());
            }
            let entry = by_svc.entry(b.service_name).or_default();
            let port_key = (b.port_number, b.port_name);
            if !entry.contains(&port_key) {
                entry.push(port_key);
            }
        }
        for svc_name in order {
            let ports = &by_svc[&svc_name];
            check_backend_service(ev, ns, &svc_name, ports, false, &mut body);
        }
    }

    // TLS Secrets.
    let tls_entries = d
        .pointer("/spec/tls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let tls_secrets = ingress_tls_secrets(ev.obj);
    let has_default_cert_tls = tls_entries.iter().any(|t| {
        t.get("secretName")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    });
    if !tls_secrets.is_empty() || has_default_cert_tls {
        body.push(Finding::new(0, Level::Heading, "TLS"));
        if has_default_cert_tls {
            body.push(Finding::new(
                1,
                Level::Info,
                "TLS entry without secretName uses the controller default certificate",
            ));
        }
        for sec_name in tls_secrets {
            let key = (ns.to_string(), sec_name.clone());
            let target = Target {
                plural: "secrets".into(),
                namespace: (!ns.is_empty()).then(|| ns.to_string()),
                name: sec_name.clone(),
            };
            let label = format!("TLS Secret/{sec_name}");
            match ev.extra.secrets.get(&key) {
                Some(Lookup::Found(sec)) => {
                    body.extend(check_tls_secret(sec, &label, now, true, target));
                }
                Some(Lookup::NotFound) => {
                    body.push(
                        Finding::new(1, Level::Critical, format!("{label} does not exist"))
                            .with_target(target),
                    );
                }
                Some(Lookup::Unknown(err)) => {
                    body.push(
                        Finding::new(1, Level::Warn, format!("{label} could not be read ({err})"))
                            .with_target(target),
                    );
                }
                None => {
                    body.push(
                        Finding::new(1, Level::Warn, format!("{label} was not checked"))
                            .with_target(target),
                    );
                }
            }
        }
    }

    let level = worst_level(&body);
    let headline = match level {
        Level::Good => format!("Ingress/{name} is healthy"),
        Level::Critical => format!("Ingress/{name} is unhealthy"),
        _ => format!("Ingress/{name} is degraded"),
    };
    out.push(Finding::new(0, level, headline));
    out.extend(body);
}

// ----- httproutes ----------------------------------------------------------

fn explain_httproute(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let route_ns = ev.obj.metadata.namespace.as_deref().unwrap_or_default();
    let mut body = Vec::new();

    // status.parents[] conditions.
    body.push(Finding::new(0, Level::Heading, "Parents"));
    let spec_parents = httproute_parent_refs(ev.obj);
    let status_parents = d
        .pointer("/status/parents")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if status_parents.is_empty() {
        if spec_parents.is_empty() {
            body.push(Finding::new(1, Level::Warn, "no parentRefs configured"));
        } else {
            body.push(Finding::new(
                1,
                Level::Warn,
                "no controller has reported status for any parentRef yet",
            ));
        }
    } else {
        for parent in status_parents {
            let pref = parent.get("parentRef");
            let p_name = pref
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let p_kind = pref
                .and_then(|p| p.get("kind"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Gateway");
            let p_group = pref
                .and_then(|p| p.get("group"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("gateway.networking.k8s.io");
            let p_ns = pref
                .and_then(|p| p.get("namespace"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(route_ns);
            let section = pref
                .and_then(|p| p.get("sectionName"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| format!(":{s}"))
                .unwrap_or_default();
            let ns_prefix = if !p_ns.is_empty() && p_ns != route_ns {
                format!("{p_ns}/")
            } else {
                String::new()
            };
            let label = format!("{p_kind}/{ns_prefix}{p_name}{section}");
            let target = (p_kind.eq_ignore_ascii_case("Gateway")
                && p_group.eq_ignore_ascii_case("gateway.networking.k8s.io")
                && p_name != "?")
                .then(|| Target {
                    plural: "gateways.gateway.networking.k8s.io".into(),
                    namespace: (!p_ns.is_empty()).then(|| p_ns.to_string()),
                    name: p_name.to_string(),
                });

            let p_conds = parent
                .get("conditions")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut cond_findings = Vec::new();
            let mut accepted_true = false;
            let mut resolved_true = false;
            for cond in p_conds {
                let ty = cstr(cond, "type");
                let status = cstr(cond, "status");
                let detail = join_reason(cstr(cond, "reason"), cstr(cond, "message"));
                match ty {
                    "Accepted" => match status {
                        "True" => accepted_true = true,
                        "False" => cond_findings.push(Finding::new(
                            2,
                            Level::Critical,
                            format!("Accepted=False: {detail}"),
                        )),
                        _ => cond_findings.push(Finding::new(
                            2,
                            Level::Warn,
                            format!("Accepted={status}: {detail}"),
                        )),
                    },
                    "ResolvedRefs" => match status {
                        "True" => resolved_true = true,
                        "False" => cond_findings.push(Finding::new(
                            2,
                            Level::Critical,
                            format!("ResolvedRefs=False: {detail}"),
                        )),
                        _ => cond_findings.push(Finding::new(
                            2,
                            Level::Warn,
                            format!("ResolvedRefs={status}: {detail}"),
                        )),
                    },
                    "PartiallyInvalid" if status == "True" => {
                        cond_findings.push(Finding::new(
                            2,
                            Level::Warn,
                            format!("PartiallyInvalid: {detail}"),
                        ));
                    }
                    _ if matches!(status, "False" | "Unknown") => {
                        cond_findings.push(Finding::new(
                            2,
                            Level::Warn,
                            format!("{ty}={status}: {detail}"),
                        ));
                    }
                    _ => {}
                }
            }
            let line_level = if cond_findings.is_empty() {
                Level::Info
            } else {
                worst_level(&cond_findings)
            };
            let state_text = if accepted_true && resolved_true && cond_findings.is_empty() {
                "Accepted · ResolvedRefs"
            } else if accepted_true && cond_findings.is_empty() {
                "Accepted"
            } else if cond_findings.is_empty() {
                "status reported"
            } else {
                "has condition errors"
            };
            let mut line = Finding::new(1, line_level, format!("{label}  {state_text}"));
            if let Some(t) = target {
                line = line.with_target(t);
            }
            body.push(line);
            body.extend(cond_findings);
        }
    }

    // Referenced parent Gateways existence & health.
    let mut seen_gws = HashSet::new();
    for pref in &spec_parents {
        if !pref.kind.eq_ignore_ascii_case("Gateway")
            || !pref.group.eq_ignore_ascii_case("gateway.networking.k8s.io")
        {
            continue;
        }
        let key = (pref.namespace.clone(), pref.name.clone());
        if !seen_gws.insert(key.clone()) {
            continue;
        }
        let label = if !pref.namespace.is_empty() && pref.namespace != route_ns {
            format!("Gateway/{}/{}", pref.namespace, pref.name)
        } else {
            format!("Gateway/{}", pref.name)
        };
        let target = Target {
            plural: "gateways.gateway.networking.k8s.io".into(),
            namespace: (!pref.namespace.is_empty()).then(|| pref.namespace.clone()),
            name: pref.name.clone(),
        };
        match ev.extra.gateways.get(&key) {
            Some(Lookup::Found(gw)) => {
                let accepted = condition(gw, "Accepted");
                let programmed = condition(gw, "Programmed");
                let mut gw_bad = false;
                for (ty, c) in [("Accepted", accepted), ("Programmed", programmed)] {
                    if let Some(cond) = c {
                        let st = cstr(cond, "status");
                        if st == "False" {
                            gw_bad = true;
                            let detail = join_reason(cstr(cond, "reason"), cstr(cond, "message"));
                            body.push(
                                Finding::new(
                                    1,
                                    Level::Critical,
                                    format!("{label} {ty}=False: {detail}"),
                                )
                                .with_target(target.clone()),
                            );
                        } else if st == "Unknown" {
                            gw_bad = true;
                            let detail = join_reason(cstr(cond, "reason"), cstr(cond, "message"));
                            body.push(
                                Finding::new(
                                    1,
                                    Level::Warn,
                                    format!("{label} {ty}=Unknown: {detail}"),
                                )
                                .with_target(target.clone()),
                            );
                        }
                    }
                }
                if !gw_bad {
                    let status = if programmed.is_some_and(|c| cstr(c, "status") == "True") {
                        "is Programmed"
                    } else if accepted.is_some_and(|c| cstr(c, "status") == "True") {
                        "is Accepted"
                    } else {
                        "exists"
                    };
                    body.push(
                        Finding::new(1, Level::Info, format!("{label} {status}"))
                            .with_target(target),
                    );
                }
            }
            Some(Lookup::NotFound) => {
                body.push(
                    Finding::new(1, Level::Critical, format!("{label} does not exist"))
                        .with_target(target),
                );
            }
            Some(Lookup::Unknown(err)) => {
                body.push(
                    Finding::new(1, Level::Warn, format!("{label} could not be read ({err})"))
                        .with_target(target),
                );
            }
            None => {}
        }
    }

    // BackendRefs.
    let backends = httproute_backend_refs(ev.obj);
    body.push(Finding::new(0, Level::Heading, "Backends"));
    if backends.is_empty() {
        body.push(Finding::new(
            1,
            Level::Warn,
            "no backendRefs configured in spec.rules",
        ));
    } else {
        let mut svc_order: Vec<(String, String)> = Vec::new();
        let mut svc_ports: HashMap<(String, String), Vec<PortRef>> = HashMap::new();
        let mut non_svc: Vec<String> = Vec::new();
        for b in backends {
            if b.kind.eq_ignore_ascii_case("Service") && b.group.is_empty() {
                let key = (b.namespace.clone(), b.name.clone());
                if !svc_ports.contains_key(&key) {
                    svc_order.push(key.clone());
                }
                let entry = svc_ports.entry(key).or_default();
                let pk = (b.port, None);
                if !entry.contains(&pk) {
                    entry.push(pk);
                }
            } else {
                let desc = format!("{}/{}", b.kind, b.name);
                if !non_svc.contains(&desc) {
                    non_svc.push(desc);
                }
            }
        }
        for (bns, bname) in svc_order {
            let ports = &svc_ports[&(bns.clone(), bname.clone())];
            let cross_ns = bns != route_ns;
            check_backend_service(ev, &bns, &bname, ports, cross_ns, &mut body);
        }
        for desc in non_svc {
            body.push(Finding::new(
                1,
                Level::Info,
                format!("non-Service backendRef {desc}"),
            ));
        }
    }

    let level = worst_level(&body);
    let headline = match level {
        Level::Good => format!("HTTPRoute/{name} is healthy"),
        Level::Critical => format!("HTTPRoute/{name} is unhealthy"),
        _ => format!("HTTPRoute/{name} is degraded"),
    };
    out.push(Finding::new(0, level, headline));
    out.extend(body);
}

// ----- horizontal pod autoscalers ------------------------------------------

fn fallback_scale_target_plural(kind: &str) -> Option<&'static str> {
    match kind {
        "Deployment" => Some("deployments"),
        "StatefulSet" => Some("statefulsets"),
        "ReplicaSet" => Some("replicasets"),
        "ReplicationController" => Some("replicationcontrollers"),
        "DaemonSet" => Some("daemonsets"),
        _ => None,
    }
}

fn explain_hpa(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let ns = ev.obj.metadata.namespace.clone();
    let min_replicas = ptr_i64(d, "/spec/minReplicas").unwrap_or(1);
    let max_replicas = ptr_i64(d, "/spec/maxReplicas").unwrap_or(0);
    let current = ptr_i64(d, "/status/currentReplicas").unwrap_or(0);
    let desired = ptr_i64(d, "/status/desiredReplicas").unwrap_or(0);

    let mut body = Vec::new();
    body.push(Finding::new(0, Level::Heading, "Scaling"));
    body.push(Finding::new(
        1,
        Level::Info,
        format!("current {current} · desired {desired} (min {min_replicas} · max {max_replicas})"),
    ));

    if max_replicas > 0 && (desired >= max_replicas || current >= max_replicas) {
        body.push(Finding::new(
            1,
            Level::Warn,
            format!("pinned at maxReplicas ({max_replicas}); cannot scale higher"),
        ));
    } else if desired != current {
        body.push(Finding::new(
            1,
            Level::Info,
            format!("scaling from {current} to {desired} replicas"),
        ));
    }

    for cond in conditions(ev.obj) {
        let ty = cstr(cond, "type");
        let status = cstr(cond, "status");
        let reason = cstr(cond, "reason");
        let detail = join_reason(reason, cstr(cond, "message"));
        match ty {
            "AbleToScale" => match status {
                "False" => body.push(Finding::new(
                    1,
                    Level::Critical,
                    format!("AbleToScale: {detail}"),
                )),
                "Unknown" => body.push(Finding::new(
                    1,
                    Level::Warn,
                    format!("AbleToScale: {detail}"),
                )),
                _ => {}
            },
            "ScalingActive" => match status {
                "False" => {
                    let lvl = if reason == "ScalingDisabled" {
                        Level::Warn
                    } else {
                        Level::Critical
                    };
                    body.push(Finding::new(1, lvl, format!("ScalingActive: {detail}")));
                }
                "Unknown" => body.push(Finding::new(
                    1,
                    Level::Warn,
                    format!("ScalingActive: {detail}"),
                )),
                _ => {}
            },
            "ScalingLimited" if status == "True" => {
                body.push(Finding::new(
                    1,
                    Level::Warn,
                    format!("ScalingLimited: {detail}"),
                ));
            }
            _ if matches!(status, "False" | "Unknown") => {
                body.push(Finding::new(1, Level::Warn, format!("{ty}: {detail}")));
            }
            _ => {}
        }
    }

    // Target workload.
    body.push(Finding::new(0, Level::Heading, "Target"));
    match hpa_scale_target_ref(ev.obj) {
        None => {
            body.push(Finding::new(
                1,
                Level::Critical,
                "spec.scaleTargetRef is missing",
            ));
        }
        Some(tref) => {
            let resolved_plural = ev
                .extra
                .scale_target
                .as_ref()
                .and_then(|(p, _)| p.clone())
                .or_else(|| fallback_scale_target_plural(&tref.kind).map(String::from));
            let target = resolved_plural.map(|plural| Target {
                plural,
                namespace: ns.clone(),
                name: tref.name.clone(),
            });
            let label = format!("{}/{}", tref.kind, tref.name);
            let mut finding = match ev.extra.scale_target.as_ref().map(|(_, l)| l) {
                Some(Lookup::Found(obj)) => {
                    let t_desired = ptr_i64(&obj.data, "/spec/replicas");
                    let t_ready = ptr_i64(&obj.data, "/status/readyReplicas");
                    match (t_ready, t_desired) {
                        (Some(r), Some(des)) => {
                            Finding::new(1, Level::Info, format!("{label}  {r}/{des} ready"))
                        }
                        _ => Finding::new(1, Level::Info, format!("{label} exists")),
                    }
                }
                Some(Lookup::NotFound) => Finding::new(
                    1,
                    Level::Critical,
                    format!("scaleTargetRef {label} does not exist"),
                ),
                Some(Lookup::Unknown(err)) => Finding::new(
                    1,
                    Level::Warn,
                    format!("scaleTargetRef {label} could not be read ({err})"),
                ),
                None => Finding::new(
                    1,
                    Level::Warn,
                    format!("scaleTargetRef {label} was not checked"),
                ),
            };
            if let Some(t) = target {
                finding = finding.with_target(t);
            }
            body.push(finding);
        }
    }

    let level = worst_level(&body);
    let headline = match level {
        Level::Good => {
            format!("HorizontalPodAutoscaler/{name} is healthy ({current}/{max_replicas} replicas)")
        }
        Level::Critical => format!("HorizontalPodAutoscaler/{name} cannot scale"),
        _ => format!("HorizontalPodAutoscaler/{name} is limited"),
    };
    out.push(Finding::new(0, level, headline));
    out.extend(body);
}

// ----- pod disruption budgets ----------------------------------------------

fn int_or_string(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn explain_pdb(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let disruptions_allowed = ptr_i64(d, "/status/disruptionsAllowed");
    let current_healthy = ptr_i64(d, "/status/currentHealthy").unwrap_or(0);
    let desired_healthy = ptr_i64(d, "/status/desiredHealthy").unwrap_or(0);
    let expected_pods = ptr_i64(d, "/status/expectedPods").unwrap_or(0);

    let mut body = Vec::new();
    body.push(Finding::new(0, Level::Heading, "Budget"));

    let mut policy_parts = Vec::new();
    if let Some(min_avail) = int_or_string(d.pointer("/spec/minAvailable")) {
        policy_parts.push(format!("minAvailable {min_avail}"));
    }
    if let Some(max_unavail) = int_or_string(d.pointer("/spec/maxUnavailable")) {
        policy_parts.push(format!("maxUnavailable {max_unavail}"));
    }
    policy_parts.push(format!("healthy {current_healthy}/{desired_healthy}"));
    policy_parts.push(format!("expected {expected_pods}"));
    if let Some(allowed) = disruptions_allowed {
        policy_parts.push(format!("disruptions allowed {allowed}"));
    }
    body.push(Finding::new(1, Level::Info, policy_parts.join(" · ")));

    if let (Some(g), Some(og)) = (
        ev.obj.metadata.generation,
        ptr_i64(d, "/status/observedGeneration"),
    ) && g != og
    {
        body.push(Finding::new(
            1,
            Level::Warn,
            format!("spec generation {g} not yet observed (controller at {og})"),
        ));
    }

    match disruptions_allowed {
        None => {
            body.push(Finding::new(
                1,
                Level::Warn,
                "controller has not populated PodDisruptionBudget status yet",
            ));
        }
        Some(_) if expected_pods == 0 => {
            body.push(Finding::new(
                1,
                Level::Warn,
                "expectedPods is 0 (selector matches no pods)",
            ));
        }
        Some(allowed) => {
            if current_healthy < desired_healthy {
                body.push(Finding::new(
                    1,
                    Level::Critical,
                    format!(
                        "currentHealthy ({current_healthy}) is below desiredHealthy ({desired_healthy})"
                    ),
                ));
            }
            if allowed == 0 {
                if current_healthy < desired_healthy {
                    body.push(Finding::new(
                        1,
                        Level::Critical,
                        format!(
                            "0 disruptions allowed — blocking node drains and upgrades ({current_healthy}/{desired_healthy} healthy)"
                        ),
                    ));
                } else {
                    body.push(Finding::new(
                        1,
                        Level::Warn,
                        "0 disruptions allowed — blocks node drains and upgrades (no disruption headroom)",
                    ));
                }
            }
        }
    }

    for cond in conditions(ev.obj) {
        let ty = cstr(cond, "type");
        let status = cstr(cond, "status");
        if status == "False" || status == "Unknown" {
            let detail = join_reason(cstr(cond, "reason"), cstr(cond, "message"));
            let lvl = if ty == "DisruptionAllowed" && expected_pods == 0 {
                Level::Info
            } else {
                Level::Warn
            };
            body.push(Finding::new(1, lvl, format!("{ty}: {detail}")));
        }
    }

    if !ev.pods_listed {
        body.push(Finding::new(
            1,
            Level::Warn,
            "matching pods could not be listed",
        ));
    } else {
        push_unready_pods(
            "Unhealthy matching pods",
            ev.pods,
            Some(MAX_PODS_SHOWN),
            &mut body,
        );
    }

    let level = worst_level(&body);
    let headline = match level {
        Level::Good => format!(
            "PodDisruptionBudget/{name} is healthy ({} disruptions allowed)",
            disruptions_allowed.unwrap_or(0)
        ),
        Level::Critical => format!("PodDisruptionBudget/{name} is blocking disruptions"),
        _ => format!("PodDisruptionBudget/{name} allows 0 disruptions or has warnings"),
    };
    out.push(Finding::new(0, level, headline));
    out.extend(body);
}

// ----- cert-manager certificates -------------------------------------------

fn cert_request_revision(cr: &DynamicObject) -> i64 {
    cr.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get("cert-manager.io/certificate-revision"))
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(-1)
}

fn explain_certificate(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let ns = ev.obj.metadata.namespace.as_deref().unwrap_or_default();
    let now = ev.extra.now.unwrap_or_else(Timestamp::now);
    let mut body = Vec::new();

    // Conditions.
    let ready = condition(ev.obj, "Ready");
    let ready_true = ready.is_some_and(|c| cstr(c, "status") == "True");
    if let Some(c) = ready {
        let status = cstr(c, "status");
        let detail = join_reason(cstr(c, "reason"), cstr(c, "message"));
        match status {
            "False" => body.push(Finding::new(
                1,
                Level::Critical,
                format!("Ready=False: {detail}"),
            )),
            "Unknown" => body.push(Finding::new(
                1,
                Level::Warn,
                format!("Ready=Unknown: {detail}"),
            )),
            _ => {}
        }
    } else {
        body.push(Finding::new(
            1,
            Level::Warn,
            "no Ready condition reported yet",
        ));
    }

    if let Some(c) = condition(ev.obj, "Issuing") {
        let status = cstr(c, "status");
        let reason = cstr(c, "reason");
        let detail = join_reason(reason, cstr(c, "message"));
        if status == "True" {
            body.push(Finding::new(1, Level::Warn, format!("Issuing: {detail}")));
        } else if status == "False" && reason == "Failed" {
            body.push(Finding::new(
                1,
                Level::Critical,
                format!("Issuing=False: {detail}"),
            ));
        }
    }

    if let Some(attempts) = ptr_i64(d, "/status/failedIssuanceAttempts").filter(|n| *n > 0) {
        let last = ptr_str(d, "/status/lastFailureTime")
            .map(|t| format!(" (last failure {})", short_datetime(t)))
            .unwrap_or_default();
        body.push(Finding::new(
            1,
            Level::Warn,
            format!("{attempts} failed issuance attempts{last}"),
        ));
    }

    // Expiry & renewal.
    let not_after = ptr_str(d, "/status/notAfter").filter(|s| !s.is_empty());
    let renewal_time = ptr_str(d, "/status/renewalTime").filter(|s| !s.is_empty());
    let mut expired = false;
    if not_after.is_some() || renewal_time.is_some() {
        body.push(Finding::new(0, Level::Heading, "Validity"));
        if let Some(raw) = not_after {
            let pretty = short_datetime(raw);
            if let Ok(ts) = raw.parse::<Timestamp>() {
                let remaining = ts.as_second() - now.as_second();
                if remaining <= 0 {
                    expired = true;
                    body.push(Finding::new(
                        1,
                        Level::Critical,
                        format!("certificate expired at {pretty}"),
                    ));
                } else if remaining <= CERT_EXPIRY_WARN_SECS {
                    body.push(Finding::new(
                        1,
                        Level::Warn,
                        format!("expires soon at {pretty} ({})", format_remaining(remaining)),
                    ));
                } else {
                    body.push(Finding::new(
                        1,
                        Level::Info,
                        format!("valid until {pretty}"),
                    ));
                }
            } else {
                body.push(Finding::new(1, Level::Info, format!("notAfter {pretty}")));
            }
        }
        if let Some(raw) = renewal_time {
            body.push(Finding::new(
                1,
                Level::Info,
                format!("renewal scheduled {}", short_datetime(raw)),
            ));
        }
    }

    // Target Secret & Issuer references.
    let secret_name = ptr_str(d, "/spec/secretName").filter(|s| !s.is_empty());
    let issuer_ref = cert_issuer_ref(ev.obj);
    if secret_name.is_some() || issuer_ref.is_some() {
        body.push(Finding::new(0, Level::Heading, "References"));
    }
    if let Some(sec_name) = secret_name {
        let key = (ns.to_string(), sec_name.to_string());
        let target = Target {
            plural: "secrets".into(),
            namespace: (!ns.is_empty()).then(|| ns.to_string()),
            name: sec_name.to_string(),
        };
        let label = format!("target Secret/{sec_name}");
        match ev.extra.secrets.get(&key) {
            Some(Lookup::Found(sec)) => {
                body.extend(check_tls_secret(sec, &label, now, false, target));
            }
            Some(Lookup::NotFound) => {
                body.push(
                    Finding::new(1, Level::Critical, format!("{label} does not exist"))
                        .with_target(target),
                );
            }
            Some(Lookup::Unknown(err)) => {
                body.push(
                    Finding::new(1, Level::Warn, format!("{label} could not be read ({err})"))
                        .with_target(target),
                );
            }
            None => {}
        }
    }

    if let Some(iref) = issuer_ref {
        let is_cluster = iref.kind.eq_ignore_ascii_case("ClusterIssuer");
        let default_plural = if is_cluster {
            "clusterissuers.cert-manager.io".to_string()
        } else {
            "issuers.cert-manager.io".to_string()
        };
        let plural = ev
            .extra
            .issuer
            .as_ref()
            .and_then(|(p, _)| p.clone())
            .unwrap_or(default_plural);
        let target = Target {
            plural,
            namespace: (!is_cluster && !ns.is_empty()).then(|| ns.to_string()),
            name: iref.name.clone(),
        };
        let label = format!("{}/{}", iref.kind, iref.name);
        match ev.extra.issuer.as_ref().map(|(_, l)| l) {
            Some(Lookup::Found(issuer)) => match condition(issuer, "Ready") {
                Some(c) if cstr(c, "status") == "True" => {
                    body.push(
                        Finding::new(1, Level::Info, format!("{label} is Ready"))
                            .with_target(target),
                    );
                }
                Some(c) => {
                    let st = cstr(c, "status");
                    let lvl = if st == "False" {
                        Level::Critical
                    } else {
                        Level::Warn
                    };
                    let detail = join_reason(cstr(c, "reason"), cstr(c, "message"));
                    body.push(
                        Finding::new(1, lvl, format!("{label} Ready={st}: {detail}"))
                            .with_target(target),
                    );
                }
                None => {
                    body.push(
                        Finding::new(
                            1,
                            Level::Warn,
                            format!("{label} reports no Ready condition"),
                        )
                        .with_target(target),
                    );
                }
            },
            Some(Lookup::NotFound) => {
                body.push(
                    Finding::new(1, Level::Critical, format!("{label} does not exist"))
                        .with_target(target),
                );
            }
            Some(Lookup::Unknown(err)) => {
                body.push(
                    Finding::new(1, Level::Warn, format!("{label} could not be read ({err})"))
                        .with_target(target),
                );
            }
            None => {}
        }
    }

    // Issuance chain: CertificateRequest -> Order -> Challenge.
    let mut chain = Vec::new();
    let cert_uid = ev.obj.metadata.uid.as_deref();
    let mut matched_crs: Vec<&DynamicObject> = match ev.extra.certificate_requests.as_ref() {
        Some(Listed::Items(items)) => items
            .iter()
            .filter(|cr| {
                cert_uid.is_some_and(|u| owned_by_uid(cr, u))
                    || cr
                        .metadata
                        .annotations
                        .as_ref()
                        .and_then(|a| a.get("cert-manager.io/certificate-name"))
                        .is_some_and(|n| n == name)
            })
            .collect(),
        Some(Listed::Unavailable(err)) => {
            if !ready_true {
                chain.push(Finding::new(
                    1,
                    Level::Warn,
                    format!("CertificateRequests could not be listed ({err})"),
                ));
            }
            Vec::new()
        }
        None => Vec::new(),
    };
    matched_crs.sort_by_key(|cr| {
        (
            std::cmp::Reverse(cert_request_revision(cr)),
            std::cmp::Reverse(cr.metadata.creation_timestamp.as_ref().map(|t| t.0)),
        )
    });

    let all_orders: &[DynamicObject] = match ev.extra.orders.as_ref() {
        Some(Listed::Items(items)) => items.as_slice(),
        Some(Listed::Unavailable(err)) => {
            if !ready_true {
                chain.push(Finding::new(
                    1,
                    Level::Warn,
                    format!("ACME Orders could not be listed ({err})"),
                ));
            }
            &[]
        }
        None => &[],
    };
    let all_challenges: &[DynamicObject] = match ev.extra.challenges.as_ref() {
        Some(Listed::Items(items)) => items.as_slice(),
        Some(Listed::Unavailable(err)) => {
            if !ready_true {
                chain.push(Finding::new(
                    1,
                    Level::Warn,
                    format!("ACME Challenges could not be listed ({err})"),
                ));
            }
            &[]
        }
        None => &[],
    };

    let mut seen_orders = HashSet::new();
    let mut seen_challenges = HashSet::new();
    for cr in matched_crs.iter().take(MAX_CRS_SHOWN) {
        let cr_name = cr.metadata.name.clone().unwrap_or_default();
        let cr_ns = cr.metadata.namespace.clone();
        let cr_target = Target {
            plural: "certificaterequests.cert-manager.io".into(),
            namespace: cr_ns,
            name: cr_name.clone(),
        };
        let (cr_level, cr_summary) = describe_cert_request(cr);
        chain.push(
            Finding::new(
                1,
                cr_level,
                format!("CertificateRequest/{cr_name}  {cr_summary}"),
            )
            .with_target(cr_target),
        );

        let Some(cr_uid) = cr.metadata.uid.as_deref() else {
            continue;
        };
        let mut orders_shown = 0;
        for order in all_orders {
            if orders_shown >= MAX_ORDERS_SHOWN {
                break;
            }
            if !owned_by_uid(order, cr_uid) {
                continue;
            }
            let order_name = order.metadata.name.clone().unwrap_or_default();
            if !seen_orders.insert(order_name.clone()) {
                continue;
            }
            orders_shown += 1;
            let state = ptr_str(&order.data, "/status/state").unwrap_or("unknown");
            let reason = ptr_str(&order.data, "/status/reason").unwrap_or_default();
            let o_lvl = acme_state_level(state);
            let detail = if reason.is_empty() {
                state.to_string()
            } else {
                format!("{state}: {}", one_line(reason))
            };
            chain.push(
                Finding::new(2, o_lvl, format!("Order/{order_name}  {detail}")).with_target(
                    Target {
                        plural: "orders.acme.cert-manager.io".into(),
                        namespace: order.metadata.namespace.clone(),
                        name: order_name,
                    },
                ),
            );

            let Some(order_uid) = order.metadata.uid.as_deref() else {
                continue;
            };
            let mut ch_shown = 0;
            for ch in all_challenges {
                if ch_shown >= MAX_CHALLENGES_SHOWN {
                    break;
                }
                if !owned_by_uid(ch, order_uid) {
                    continue;
                }
                let ch_name = ch.metadata.name.clone().unwrap_or_default();
                if !seen_challenges.insert(ch_name.clone()) {
                    continue;
                }
                ch_shown += 1;
                let ch_state = ptr_str(&ch.data, "/status/state").unwrap_or("unknown");
                let ch_type = ptr_str(&ch.data, "/spec/type").unwrap_or("?");
                let dns_name = ptr_str(&ch.data, "/spec/dnsName").unwrap_or("?");
                let ch_reason = ptr_str(&ch.data, "/status/reason").unwrap_or_default();
                let ch_lvl = acme_state_level(ch_state);
                let detail = if ch_reason.is_empty() {
                    ch_state.to_string()
                } else {
                    format!("{ch_state}: {}", one_line(ch_reason))
                };
                chain.push(
                    Finding::new(
                        2,
                        ch_lvl,
                        format!("Challenge/{ch_name} ({ch_type} {dns_name})  {detail}"),
                    )
                    .with_target(Target {
                        plural: "challenges.acme.cert-manager.io".into(),
                        namespace: ch.metadata.namespace.clone(),
                        name: ch_name,
                    }),
                );
            }
        }
    }

    if !chain.is_empty() {
        body.push(Finding::new(0, Level::Heading, "Issuance chain"));
        body.extend(chain);
    }

    let level = worst_level(&body);
    let headline = if expired {
        format!("Certificate/{name} is expired")
    } else if !ready_true && level == Level::Critical {
        format!("Certificate/{name} is not Ready")
    } else {
        match level {
            Level::Good => format!("Certificate/{name} is Ready"),
            Level::Critical => format!("Certificate/{name} is unhealthy"),
            _ => format!("Certificate/{name} is issuing or degraded"),
        }
    };
    out.push(Finding::new(0, level, headline));
    out.extend(body);
}

fn describe_cert_request(cr: &DynamicObject) -> (Level, String) {
    if let Some(c) = condition(cr, "Denied")
        && cstr(c, "status") == "True"
    {
        return (
            Level::Critical,
            format!(
                "Denied: {}",
                join_reason(cstr(c, "reason"), cstr(c, "message"))
            ),
        );
    }
    if let Some(c) = condition(cr, "InvalidRequest")
        && cstr(c, "status") == "True"
    {
        return (
            Level::Critical,
            format!(
                "InvalidRequest: {}",
                join_reason(cstr(c, "reason"), cstr(c, "message"))
            ),
        );
    }
    if let Some(c) = condition(cr, "Ready") {
        let st = cstr(c, "status");
        let detail = join_reason(cstr(c, "reason"), cstr(c, "message"));
        return match st {
            "True" => (Level::Info, "Ready".into()),
            "False" => (Level::Critical, format!("Ready=False: {detail}")),
            _ => (Level::Warn, format!("Ready={st}: {detail}")),
        };
    }
    if let Some(c) = condition(cr, "Approved")
        && cstr(c, "status") == "False"
    {
        return (Level::Warn, "waiting for approval".into());
    }
    (Level::Info, "pending".into())
}

fn acme_state_level(state: &str) -> Level {
    match state {
        "valid" => Level::Info,
        "errored" | "invalid" | "expired" => Level::Critical,
        _ => Level::Warn,
    }
}

// ----- external-secrets ExternalSecret -------------------------------------

fn explain_external_secret(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let d = &ev.obj.data;
    let ns = ev.obj.metadata.namespace.as_deref().unwrap_or_default();
    let mut body = Vec::new();

    // Conditions.
    let ready = condition(ev.obj, "Ready");
    let ready_true = ready.is_some_and(|c| cstr(c, "status") == "True");
    match ready {
        Some(c) => {
            let status = cstr(c, "status");
            let reason = cstr(c, "reason");
            let detail = join_reason(reason, cstr(c, "message"));
            match status {
                "False" => {
                    body.push(Finding::new(
                        1,
                        Level::Critical,
                        format!("Ready=False: {detail}"),
                    ));
                }
                "Unknown" => {
                    body.push(Finding::new(
                        1,
                        Level::Warn,
                        format!("Ready=Unknown: {detail}"),
                    ));
                }
                _ => {}
            }
        }
        None => {
            body.push(Finding::new(
                1,
                Level::Warn,
                "no Ready condition reported yet",
            ));
        }
    }

    for cond in conditions(ev.obj) {
        let ty = cstr(cond, "type");
        if ty == "Ready" {
            continue;
        }
        let status = cstr(cond, "status");
        let detail = join_reason(cstr(cond, "reason"), cstr(cond, "message"));
        if ty == "SecretSyncedError" && status == "True" {
            body.push(Finding::new(
                1,
                Level::Critical,
                format!("SecretSyncedError: {detail}"),
            ));
        } else if matches!(status, "False" | "Unknown") {
            body.push(Finding::new(
                1,
                Level::Warn,
                format!("{ty}={status}: {detail}"),
            ));
        }
    }

    // Sync schedule.
    body.push(Finding::new(0, Level::Heading, "Sync"));
    let interval = ptr_str(d, "/spec/refreshInterval")
        .filter(|s| !s.is_empty())
        .unwrap_or("1h");
    let synced = match ptr_str(d, "/status/refreshTime").filter(|s| !s.is_empty()) {
        Some(t) => format!("last synced {}", short_datetime(t)),
        None => "never synced".into(),
    };
    let policy = ptr_str(d, "/spec/refreshPolicy")
        .filter(|s| !s.is_empty())
        .map(|p| format!(" · policy {p}"))
        .unwrap_or_default();
    body.push(Finding::new(
        1,
        Level::Info,
        format!("refreshInterval {interval} · {synced}{policy}"),
    ));

    // SecretStore / ClusterSecretStore and target Secret references.
    body.push(Finding::new(0, Level::Heading, "References"));
    let store_refs = external_secret_store_refs(ev.obj);
    if store_refs.is_empty() {
        body.push(Finding::new(1, Level::Warn, "no secretStoreRef configured"));
    }
    for sref in store_refs {
        let is_cluster = sref.kind.eq_ignore_ascii_case("ClusterSecretStore");
        let store_ns = if is_cluster { "" } else { ns };
        let key = (sref.kind.clone(), store_ns.to_string(), sref.name.clone());
        let default_plural = if is_cluster {
            "clustersecretstores.external-secrets.io".to_string()
        } else {
            "secretstores.external-secrets.io".to_string()
        };
        let label = format!("{}/{}", sref.kind, sref.name);
        let (plural, lookup) = match ev.extra.secret_stores.get(&key) {
            Some((p, l)) => (p.clone().unwrap_or(default_plural), Some(l)),
            None => (default_plural, None),
        };
        let target = Target {
            plural,
            namespace: (!is_cluster && !ns.is_empty()).then(|| ns.to_string()),
            name: sref.name.clone(),
        };
        match lookup {
            Some(Lookup::Found(store)) => match condition(store, "Ready") {
                Some(c) if cstr(c, "status") == "True" => {
                    body.push(
                        Finding::new(1, Level::Info, format!("{label} is Ready"))
                            .with_target(target),
                    );
                }
                Some(c) => {
                    let st = cstr(c, "status");
                    let lvl = if st == "False" {
                        Level::Critical
                    } else {
                        Level::Warn
                    };
                    let detail = join_reason(cstr(c, "reason"), cstr(c, "message"));
                    body.push(
                        Finding::new(1, lvl, format!("{label} Ready={st}: {detail}"))
                            .with_target(target),
                    );
                }
                None => {
                    body.push(
                        Finding::new(
                            1,
                            Level::Warn,
                            format!("{label} reports no Ready condition"),
                        )
                        .with_target(target),
                    );
                }
            },
            Some(Lookup::NotFound) => {
                body.push(
                    Finding::new(1, Level::Critical, format!("{label} does not exist"))
                        .with_target(target),
                );
            }
            Some(Lookup::Unknown(err)) => {
                body.push(
                    Finding::new(1, Level::Warn, format!("{label} could not be read ({err})"))
                        .with_target(target),
                );
            }
            None => {
                body.push(
                    Finding::new(1, Level::Warn, format!("{label} was not checked"))
                        .with_target(target),
                );
            }
        }
    }

    if let Some(target_name) = external_secret_target_name(ev.obj) {
        let creation_policy = ptr_str(d, "/spec/target/creationPolicy");
        let key = (ns.to_string(), target_name.clone());
        let target = Target {
            plural: "secrets".into(),
            namespace: (!ns.is_empty()).then(|| ns.to_string()),
            name: target_name.clone(),
        };
        let label = format!("target Secret/{target_name}");
        match ev.extra.secrets.get(&key) {
            Some(Lookup::Found(sec)) => {
                let keys = sec
                    .data
                    .get("data")
                    .and_then(Value::as_object)
                    .map_or(0, serde_json::Map::len);
                body.push(
                    Finding::new(1, Level::Info, format!("{label} exists ({keys} keys)"))
                        .with_target(target),
                );
            }
            Some(Lookup::NotFound) if creation_policy == Some("None") => {
                body.push(
                    Finding::new(
                        1,
                        Level::Info,
                        format!("{label} does not exist (creationPolicy: None)"),
                    )
                    .with_target(target),
                );
            }
            Some(Lookup::NotFound) => {
                body.push(
                    Finding::new(1, Level::Critical, format!("{label} does not exist"))
                        .with_target(target),
                );
            }
            Some(Lookup::Unknown(err)) => {
                body.push(
                    Finding::new(1, Level::Warn, format!("{label} could not be read ({err})"))
                        .with_target(target),
                );
            }
            None => {}
        }
    }

    let level = worst_level(&body);
    let headline = match level {
        Level::Good => format!("ExternalSecret/{name} is synced"),
        Level::Critical if !ready_true => format!("ExternalSecret/{name} failed to sync"),
        Level::Critical => format!("ExternalSecret/{name} is unhealthy"),
        _ => format!("ExternalSecret/{name} is degraded"),
    };
    out.push(Finding::new(0, level, headline));
    out.extend(body);
}

// ----- generic condition-based objects -------------------------------------

fn explain_generic(ev: &Evidence, name: &str, out: &mut Vec<Finding>) {
    let kind = ev.kind;
    let ready = condition(ev.obj, "Ready");
    match ready {
        Some(c) => {
            let status = cstr(c, "status");
            let reason = cstr(c, "reason");
            let msg = cstr(c, "message");
            let (level, verb) = match status {
                "True" => (Level::Good, "is Ready"),
                "False" => (Level::Critical, "is not Ready"),
                _ => (Level::Warn, "readiness is Unknown"),
            };
            out.push(Finding::new(0, level, format!("{kind}/{name} {verb}")));
            let detail = join_reason(reason, msg);
            if !detail.is_empty() {
                out.push(Finding::new(1, level, detail));
            }
        }
        None => {
            out.push(Finding::new(
                0,
                Level::Info,
                format!("{kind}/{name} exposes no Ready condition to assess"),
            ));
        }
    }

    // Generic conditions report a problem when False or Unknown.
    for cond in conditions(ev.obj) {
        let ty = cstr(cond, "type");
        if ty == "Ready" {
            continue;
        }
        let status = cstr(cond, "status");
        if status == "Unknown" || status == "False" {
            let detail = join_reason(cstr(cond, "reason"), cstr(cond, "message"));
            out.push(Finding::new(1, Level::Warn, format!("{ty}: {detail}")));
        }
    }
}

// ----- events --------------------------------------------------------------

fn append_events(ev: &Evidence, out: &mut Vec<Finding>) {
    // Warning events are the useful ones; sort newest first and cap the list.
    let mut warnings: Vec<&DynamicObject> = ev
        .events
        .iter()
        .filter(|e| ptr_str(&e.data, "/type") == Some("Warning"))
        .collect();
    if warnings.is_empty() {
        return;
    }
    // Newest first. Deliberately a *stable* sort: events routinely share a
    // timestamp, and preserving the API server's order for those reads better
    // than an arbitrary shuffle.
    warnings.sort_by_key(|e| std::cmp::Reverse(event_timestamp(e, ev.events_v1)));
    out.push(Finding::new(0, Level::Heading, "Recent evidence"));
    for e in warnings.into_iter().take(6) {
        let reason = ptr_str(&e.data, "/reason").unwrap_or_default();
        let msg = event_message(e, ev.events_v1);
        let when = format_event_time(e, ev.events_v1);
        let text = format!("{when}  {reason}: {msg}");
        out.push(Finding::new(1, Level::Evidence, text));
    }
}

// ----- pod diagnostics -----------------------------------------------------

/// The most salient status string for a pod, mirroring the table's STATUS
/// (a container's waiting/terminated reason wins over the phase).
fn pod_status(pod: &DynamicObject) -> String {
    if pod.metadata.deletion_timestamp.is_some() {
        return "Terminating".into();
    }
    for cs in init_container_statuses(pod) {
        if let Some(r) = ptr_str(cs, "/state/waiting/reason")
            && r != "ContainerCreating"
            && r != "PodInitializing"
        {
            return format!("Init:{r}");
        }
        if let Some(term) = cs.pointer("/state/terminated") {
            let reason = term.get("reason").and_then(Value::as_str);
            let exit_code = term.get("exitCode").and_then(Value::as_i64);
            if let Some(r) = reason.filter(|r| !r.is_empty() && *r != "Completed") {
                return format!("Init:{r}");
            }
            if let Some(code) = exit_code.filter(|c| *c != 0) {
                return format!("Init:ExitCode:{code}");
            }
        }
    }
    for cs in container_statuses(pod) {
        if let Some(r) = ptr_str(cs, "/state/waiting/reason")
            && r != "ContainerCreating"
        {
            return r.to_string();
        }
    }
    for cs in container_statuses(pod) {
        if let Some(r) = ptr_str(cs, "/state/terminated/reason")
            && r != "Completed"
        {
            return r.to_string();
        }
    }
    ptr_str(&pod.data, "/status/phase")
        .unwrap_or("Unknown")
        .to_string()
}

fn pod_finished(pod: &DynamicObject) -> bool {
    matches!(
        ptr_str(&pod.data, "/status/phase"),
        Some("Succeeded" | "Failed")
    )
}

fn pod_ready_counts(pod: &DynamicObject) -> (usize, usize) {
    let statuses = container_statuses(pod);
    let total = statuses.len();
    let ready = statuses
        .iter()
        .filter(|c| c.get("ready").and_then(Value::as_bool) == Some(true))
        .count();
    (ready, total)
}

fn pod_is_ready(pod: &DynamicObject) -> bool {
    if pod.metadata.deletion_timestamp.is_some() {
        return false;
    }
    // A pod is healthy when its Ready condition is True, or (Succeeded) it
    // completed. Fall back to container readiness when conditions are absent.
    if let Some(c) = condition(pod, "Ready")
        && cstr(c, "status") == "True"
    {
        return true;
    }
    if ptr_str(&pod.data, "/status/phase") == Some("Succeeded") {
        return true;
    }
    let (rdy, total) = pod_ready_counts(pod);
    total > 0 && rdy == total && condition(pod, "Ready").is_none()
}

fn pod_level(status: &str) -> Level {
    let reason = status.strip_prefix("Init:").unwrap_or(status);
    if reason.starts_with("ExitCode:") {
        return Level::Critical;
    }
    match reason {
        "CrashLoopBackOff"
        | "ImagePullBackOff"
        | "ErrImagePull"
        | "OOMKilled"
        | "Error"
        | "Evicted"
        | "CreateContainerConfigError"
        | "CreateContainerError"
        | "InvalidImageName"
        | "RunContainerError" => Level::Critical,
        "Completed" | "Succeeded" => Level::Info,
        _ => Level::Warn,
    }
}

/// Per-container problems for one pod: waiting/terminated reasons, crash-loop
/// last-exit detail, OOM kills, restart counts, and probe failures.
fn pod_problems(pod: &DynamicObject) -> Vec<(Level, String)> {
    let mut out = Vec::new();

    // Unschedulable / pending scheduling shows up on the PodScheduled condition.
    if let Some(c) = condition(pod, "PodScheduled")
        && cstr(c, "status") == "False"
    {
        let detail = join_reason(cstr(c, "reason"), cstr(c, "message"));
        out.push((Level::Critical, format!("not scheduled: {detail}")));
    }

    for cs in init_container_statuses(pod) {
        let cname = cs.get("name").and_then(Value::as_str).unwrap_or("?");
        let label = format!("init {cname}");
        let sidecar = is_sidecar_init(pod, cname);
        push_container_problem(cs, &label, true, sidecar, &mut out);
    }

    for cs in container_statuses(pod) {
        let cname = cs.get("name").and_then(Value::as_str).unwrap_or("?");
        push_container_problem(cs, cname, false, false, &mut out);
    }
    out
}

fn push_container_problem(
    cs: &Value,
    label: &str,
    init: bool,
    sidecar: bool,
    out: &mut Vec<(Level, String)>,
) {
    let restarts = cs.get("restartCount").and_then(Value::as_i64).unwrap_or(0);
    let ready = cs.get("ready").and_then(Value::as_bool) == Some(true);

    if let Some(reason) = ptr_str(cs, "/state/waiting/reason") {
        if reason == "ContainerCreating" || reason == "PodInitializing" {
            out.push((Level::Info, format!("{label}: {reason}")));
            return;
        }
        let msg = ptr_str(cs, "/state/waiting/message").unwrap_or_default();
        // For a crash loop the *last* termination explains the cause.
        let last = last_termination(cs);
        let mut text = format!("{label}: {reason}");
        if let Some((lreason, code)) = &last
            && reason == "CrashLoopBackOff"
        {
            text.push_str(&format!(
                " (last: {lreason}, exit {code}, {restarts} restarts)"
            ));
        }
        if !msg.is_empty() && reason != "CrashLoopBackOff" {
            text.push_str(&format!(" — {}", one_line(msg)));
        }
        out.push((pod_level(reason), text));
    } else if let Some(term) = cs.pointer("/state/terminated") {
        let reason = term.get("reason").and_then(Value::as_str);
        let code = term.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
        let completed = reason == Some("Completed") || (reason.is_none() && code == 0);
        if !completed {
            let reason = reason.filter(|r| !r.is_empty()).unwrap_or("Error");
            out.push((
                pod_level(reason),
                format!("{label}: terminated {reason} (exit {code})"),
            ));
        } else if restarts > 0
            && let Some((lreason, last_code)) = last_termination(cs)
        {
            out.push((
                Level::Warn,
                format!("{label}: {restarts} restarts (last: {lreason}, exit {last_code})"),
            ));
        }
    } else if !ready {
        if init && !sidecar {
            if cs.pointer("/state/running").is_some() {
                out.push((Level::Info, format!("{label}: running")));
            }
        } else {
            // Running but not ready: almost always a failing readiness probe.
            out.push((
                Level::Warn,
                format!("{label}: running but not ready (readiness probe failing?)"),
            ));
        }
    } else if restarts > 0 {
        // Healthy now, but it has restarted — surface the OOM/last cause.
        if let Some((lreason, code)) = last_termination(cs) {
            out.push((
                Level::Warn,
                format!("{label}: {restarts} restarts (last: {lreason}, exit {code})"),
            ));
        }
    }
}

/// `(reason, exitCode)` of a container's last termination, if any.
fn last_termination(cs: &Value) -> Option<(String, i64)> {
    let term = cs.pointer("/lastState/terminated")?;
    let reason = term
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("Error")
        .to_string();
    let code = term.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
    Some((reason, code))
}

// ----- small accessors -----------------------------------------------------

fn container_statuses(pod: &DynamicObject) -> Vec<&Value> {
    pod.data
        .pointer("/status/containerStatuses")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn init_container_statuses(pod: &DynamicObject) -> Vec<&Value> {
    pod.data
        .pointer("/status/initContainerStatuses")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn is_sidecar_init(pod: &DynamicObject, name: &str) -> bool {
    pod.data
        .pointer("/spec/initContainers")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter().any(|c| {
                c.get("name").and_then(Value::as_str) == Some(name)
                    && c.get("restartPolicy").and_then(Value::as_str) == Some("Always")
            })
        })
}

fn conditions(obj: &DynamicObject) -> Vec<&Value> {
    obj.data
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn condition<'a>(obj: &'a DynamicObject, ty: &str) -> Option<&'a Value> {
    conditions(obj)
        .into_iter()
        .find(|c| c.get("type").and_then(Value::as_str) == Some(ty))
}

fn cstr<'a>(cond: &'a Value, key: &str) -> &'a str {
    cond.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn ptr_str<'a>(v: &'a Value, p: &str) -> Option<&'a str> {
    v.pointer(p).and_then(Value::as_str)
}

fn ptr_i64(v: &Value, p: &str) -> Option<i64> {
    v.pointer(p).and_then(Value::as_i64)
}

/// Join a condition's reason and message into `Reason: message`, dropping
/// whichever is empty.
fn join_reason(reason: &str, msg: &str) -> String {
    match (reason.is_empty(), msg.is_empty()) {
        (false, false) => format!("{reason}: {}", one_line(msg)),
        (false, true) => reason.to_string(),
        (true, false) => one_line(msg),
        (true, true) => "(no detail)".into(),
    }
}

fn event_message(e: &DynamicObject, events_v1: bool) -> String {
    let d = &e.data;
    let raw = if events_v1 {
        ptr_str(d, "/note").or_else(|| ptr_str(d, "/message"))
    } else {
        ptr_str(d, "/message").or_else(|| ptr_str(d, "/note"))
    }
    .unwrap_or_default();
    one_line(raw)
}

fn event_time_raw(e: &DynamicObject, events_v1: bool) -> Option<&str> {
    let d = &e.data;
    if events_v1 {
        ptr_str(d, "/series/lastObservedTime")
            .or_else(|| ptr_str(d, "/eventTime"))
            .or_else(|| ptr_str(d, "/deprecatedLastTimestamp"))
    } else {
        ptr_str(d, "/lastTimestamp").or_else(|| ptr_str(d, "/eventTime"))
    }
}

fn event_timestamp(e: &DynamicObject, events_v1: bool) -> Option<Timestamp> {
    event_time_raw(e, events_v1)
        .and_then(|raw| raw.parse::<Timestamp>().ok())
        .or_else(|| e.metadata.creation_timestamp.as_ref().map(|ts| ts.0))
}

fn format_event_time(e: &DynamicObject, events_v1: bool) -> String {
    if let Some(ts) = event_timestamp(e, events_v1) {
        return ts.strftime("%H:%M:%S").to_string();
    }
    event_time_raw(e, events_v1)
        .map(str::trim)
        .unwrap_or_default()
        .to_string()
}

/// `2026-10-06 10:00:05` in UTC from a [`Timestamp`].
fn format_short_datetime(ts: Timestamp) -> String {
    ts.strftime("%Y-%m-%d %H:%M:%S").to_string()
}

/// `2026-10-06 10:00:05` in UTC from an RFC 3339 time.
fn short_datetime(raw: &str) -> String {
    match raw.parse::<Timestamp>() {
        Ok(ts) => format_short_datetime(ts),
        Err(_) => raw.trim().to_string(),
    }
}

use crate::text::one_line;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> DynamicObject {
        serde_json::from_value(v).unwrap()
    }

    static EMPTY_EXTRA: std::sync::LazyLock<ExtraEvidence> =
        std::sync::LazyLock::new(ExtraEvidence::default);

    fn ev<'a>(
        kind: &'a str,
        plural: &'a str,
        o: &'a DynamicObject,
        pods: &'a [DynamicObject],
        events: &'a [DynamicObject],
    ) -> Evidence<'a> {
        Evidence {
            kind,
            plural,
            obj: o,
            pods,
            pods_listed: true,
            related: &[],
            related_listed: true,
            storage_classes: None,
            events,
            events_v1: false,
            extra: &EMPTY_EXTRA,
        }
    }

    fn ev_extra<'a>(
        kind: &'a str,
        plural: &'a str,
        o: &'a DynamicObject,
        pods: &'a [DynamicObject],
        extra: &'a ExtraEvidence,
    ) -> Evidence<'a> {
        Evidence {
            kind,
            plural,
            obj: o,
            pods,
            pods_listed: true,
            related: &[],
            related_listed: true,
            storage_classes: None,
            events: &[],
            events_v1: false,
            extra,
        }
    }

    fn texts(f: &[Finding]) -> Vec<String> {
        f.iter().map(|x| x.text.clone()).collect()
    }

    #[test]
    fn healthy_deployment_reads_good() {
        let d = obj(json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "api", "generation": 3},
            "spec": {"replicas": 3},
            "status": {"readyReplicas": 3, "updatedReplicas": 3, "availableReplicas": 3,
                       "replicas": 3, "observedGeneration": 3}
        }));
        let f = explain(&ev("Deployment", "deployments", &d, &[], &[]));
        assert_eq!(f[0].level, Level::Good);
        assert!(f[0].text.contains("healthy"));
    }

    #[test]
    fn stalled_rollout_flags_progress_deadline_and_blocking_pods() {
        let d = obj(json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "api", "generation": 5},
            "spec": {"replicas": 5},
            "status": {
                "readyReplicas": 2, "updatedReplicas": 3, "availableReplicas": 2,
                "replicas": 5, "observedGeneration": 5,
                "conditions": [
                    {"type": "Available", "status": "False", "reason": "MinimumReplicasUnavailable",
                     "message": "Deployment does not have minimum availability."},
                    {"type": "Progressing", "status": "False", "reason": "ProgressDeadlineExceeded",
                     "message": "ReplicaSet api-7df9 has timed out progressing."}
                ]
            }
        }));
        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "api-7df9-r2m9", "namespace": "prod"},
            "status": {
                "phase": "Pending",
                "conditions": [{"type": "Ready", "status": "False"}],
                "containerStatuses": [{
                    "name": "api", "ready": false, "restartCount": 0,
                    "state": {"waiting": {"reason": "ImagePullBackOff",
                        "message": "Back-off pulling image ghcr.io/acme/api:1.8.2"}}
                }]
            }
        }));
        let f = explain(&ev(
            "Deployment",
            "deployments",
            &d,
            std::slice::from_ref(&pod),
            &[],
        ));
        let all = texts(&f).join("\n");
        assert!(
            f[0].level == Level::Critical && f[0].text.contains("degraded"),
            "{all}"
        );
        assert!(all.contains("desired 5 → updated 3 → ready 2"), "{all}");
        assert!(all.contains("ProgressDeadlineExceeded"), "{all}");
        assert!(all.contains("Available"), "{all}");
        // Blocking pod is listed and carries a jump target.
        let blocker = f.iter().find(|x| x.text.contains("api-7df9-r2m9")).unwrap();
        assert_eq!(
            blocker.target.as_ref().unwrap(),
            &Target {
                plural: "pods".into(),
                namespace: Some("prod".into()),
                name: "api-7df9-r2m9".into()
            }
        );
        assert!(all.contains("ImagePullBackOff"), "{all}");
    }

    #[test]
    fn crashloop_pod_reports_last_exit_and_restarts() {
        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "worker-0"},
            "status": {
                "phase": "Running",
                "conditions": [{"type": "Ready", "status": "False"}],
                "containerStatuses": [{
                    "name": "worker", "ready": false, "restartCount": 7,
                    "state": {"waiting": {"reason": "CrashLoopBackOff", "message": "back-off 5m0s"}},
                    "lastState": {"terminated": {"reason": "Error", "exitCode": 1}}
                }]
            }
        }));
        let f = explain(&ev("Pod", "pods", &pod, &[], &[]));
        let all = texts(&f).join("\n");
        assert!(f[0].level == Level::Critical, "{all}");
        assert!(all.contains("CrashLoopBackOff"), "{all}");
        assert!(all.contains("last: Error, exit 1, 7 restarts"), "{all}");
    }

    #[test]
    fn oom_and_probe_failures_are_detected() {
        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "svc-1"},
            "status": {
                "phase": "Running",
                "conditions": [{"type": "Ready", "status": "False"}],
                "containerStatuses": [
                    {"name": "app", "ready": false, "restartCount": 0, "state": {"running": {}}},
                    {"name": "cache", "ready": true, "restartCount": 2, "state": {"running": {}},
                     "lastState": {"terminated": {"reason": "OOMKilled", "exitCode": 137}}}
                ]
            }
        }));
        let f = explain(&ev("Pod", "pods", &pod, &[], &[]));
        let all = texts(&f).join("\n");
        assert!(all.contains("running but not ready"), "{all}");
        assert!(
            all.contains("OOMKilled") && all.contains("exit 137"),
            "{all}"
        );
    }

    #[test]
    fn unschedulable_pod_is_explained() {
        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "big"},
            "status": {
                "phase": "Pending",
                "conditions": [{"type": "PodScheduled", "status": "False",
                    "reason": "Unschedulable",
                    "message": "0/3 nodes are available: 3 Insufficient cpu."}]
            }
        }));
        let f = explain(&ev("Pod", "pods", &pod, &[], &[]));
        let all = texts(&f).join("\n");
        assert!(all.contains("not scheduled"), "{all}");
        assert!(all.contains("Insufficient cpu"), "{all}");
    }

    #[test]
    fn generic_object_uses_ready_condition() {
        let widget = obj(json!({
            "apiVersion": "example.io/v1", "kind": "Widget",
            "metadata": {"name": "demo"},
            "status": {"conditions": [
                {"type": "Ready", "status": "False", "reason": "Failed",
                 "message": "reconcile errored"}
            ]}
        }));
        let f = explain(&ev("Widget", "widgets", &widget, &[], &[]));
        assert_eq!(f[0].level, Level::Critical);
        assert!(f[0].text.contains("is not Ready"));
        assert!(texts(&f).join("\n").contains("reconcile errored"));
    }

    #[test]
    fn warning_events_appended_newest_first() {
        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p"},
            "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}],
                       "containerStatuses": [{"name": "c", "ready": true, "state": {"running": {}}}]}
        }));
        let e1 = obj(
            json!({"type": "Warning", "reason": "BackOff", "message": "older",
            "lastTimestamp": "2026-01-01T14:03:00Z"}),
        );
        let e2 = obj(
            json!({"type": "Warning", "reason": "Failed", "message": "newer",
            "lastTimestamp": "2026-01-01T14:05:00Z"}),
        );
        let e3 = obj(
            json!({"type": "Normal", "reason": "Pulled", "message": "ignored",
            "lastTimestamp": "2026-01-01T14:06:00Z"}),
        );
        let events = [e1, e2, e3];
        let f = explain(&ev("Pod", "pods", &pod, &[], &events));
        let ev_lines: Vec<_> = f.iter().filter(|x| x.level == Level::Evidence).collect();
        assert_eq!(ev_lines.len(), 2, "only Warnings, Normal dropped");
        assert!(ev_lines[0].text.contains("Failed: newer"), "newest first");
        assert!(ev_lines[1].text.contains("BackOff: older"));
    }
    #[test]
    fn node_pressure_polarity_is_separate_from_readiness() {
        for condition in [
            "MemoryPressure",
            "DiskPressure",
            "PIDPressure",
            "NetworkUnavailable",
        ] {
            for state in ["True", "False", "Unknown"] {
                let node = obj(
                    json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "worker"},
                    "status": {"conditions": [{"type": "Ready", "status": "True"},
                        {"type": condition, "status": state, "reason": "ConditionReason"}]}}),
                );
                let findings = explain(&ev("Node", "nodes", &node, &[], &[]));
                assert_eq!(findings[0].level, Level::Good);
                let pressure = findings.iter().find(|f| f.text.starts_with(condition));
                if state == "False" {
                    assert!(pressure.is_none(), "{condition}={state}");
                } else {
                    assert_eq!(pressure.unwrap().level, Level::Warn, "{condition}={state}");
                    assert!(pressure.unwrap().text.contains("ConditionReason"));
                }
            }
        }
        for (state, level) in [("False", Level::Critical), ("Unknown", Level::Warn)] {
            let node = obj(
                json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "worker"},
                "status": {"conditions": [{"type": "Ready", "status": state}]}}),
            );
            assert_eq!(
                explain(&ev("Node", "nodes", &node, &[], &[]))[0].level,
                level
            );
        }
        let custom = obj(
            json!({"metadata": {"name": "custom"}, "status": {"conditions": [
            {"type": "MemoryPressure", "status": "False"}]}}),
        );
        assert!(
            explain(&ev("Custom", "customs", &custom, &[], &[]))
                .iter()
                .any(|f| f.level == Level::Warn && f.text.starts_with("MemoryPressure"))
        );
    }
    #[test]
    fn daemonset_available_count_uses_its_status_field() {
        for available in [Some(3), Some(1), Some(0), None] {
            let mut daemonset = obj(json!({"apiVersion": "apps/v1", "kind": "DaemonSet",
                "metadata": {"name": "agent"}, "status": {"desiredNumberScheduled": 3,
                    "currentNumberScheduled": 3, "updatedNumberScheduled": 3, "numberReady": 3}}));
            if let Some(n) = available {
                daemonset.data["status"]["numberAvailable"] = json!(n);
            }
            let findings = explain(&ev("DaemonSet", "daemonsets", &daemonset, &[], &[]));
            assert_eq!(findings[0].level, Level::Good);
            assert!(
                findings.iter().any(|f| f.text
                    == format!("desired 3 · ready 3 · available {}", available.unwrap_or(0)))
            );
        }
    }

    fn has(f: &[Finding], level: Level, text: &str) -> bool {
        f.iter().any(|x| x.level == level && x.text.contains(text))
    }

    #[test]
    fn failed_job_reports_its_reason_and_failed_pods() {
        let job = obj(json!({"apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "migrate"},
            "spec": {"completions": 1, "backoffLimit": 2},
            "status": {"failed": 3, "conditions": [{"type": "Failed", "status": "True",
                "reason": "BackoffLimitExceeded", "message": "Job has reached the specified backoff limit"}]}}));
        let pod = obj(json!({"metadata": {"name": "migrate-x"},
            "status": {"phase": "Failed", "containerStatuses": [{"name": "app", "ready": false,
                "restartCount": 0, "state": {"terminated": {"reason": "Error", "exitCode": 2}}}]}}));
        let f = explain(&ev("Job", "jobs", &job, std::slice::from_ref(&pod), &[]));
        assert_eq!(f[0].level, Level::Critical);
        assert_eq!(f[0].text, "Job/migrate failed");
        assert!(has(
            &f,
            Level::Critical,
            "BackoffLimitExceeded: Job has reached"
        ));
        assert!(has(&f, Level::Info, "succeeded 0/1 · active 0 · failed 3"));
        assert!(has(&f, Level::Critical, "app: terminated Error (exit 2)"));
        assert!(!f.iter().any(|x| x.text.contains("allowed failures")));
    }

    #[test]
    fn running_job_with_failures_counts_against_its_backoff_limit() {
        let job = obj(json!({"metadata": {"name": "sync"},
            "spec": {"backoffLimit": 4}, "status": {"active": 1, "failed": 2}}));
        let f = explain(&ev("Job", "jobs", &job, &[], &[]));
        assert_eq!(f[0].level, Level::Warn);
        assert_eq!(f[0].text, "Job/sync is retrying after failures");
        assert!(has(&f, Level::Warn, "2 of 4 allowed failures used"));

        let done = obj(json!({"metadata": {"name": "sync"},
            "status": {"succeeded": 1, "conditions": [{"type": "Complete", "status": "True"}]}}));
        assert_eq!(
            explain(&ev("Job", "jobs", &done, &[], &[]))[0].level,
            Level::Good
        );
    }

    #[test]
    fn cronjob_reports_its_last_run_schedule_and_blocked_runs() {
        let cron = obj(json!({"apiVersion": "batch/v1", "kind": "CronJob",
            "metadata": {"name": "report"},
            "spec": {"schedule": "*/5 * * * *", "concurrencyPolicy": "Forbid"},
            "status": {"active": [{"name": "report-3"}],
                "lastScheduleTime": "2026-10-06T10:00:00Z"}}));
        let job = |name: &str, created: &str, status: Value| {
            obj(json!({"metadata": {"name": name, "creationTimestamp": created}, "status": status}))
        };
        let jobs = [
            job(
                "report-1",
                "2026-10-06T09:50:00Z",
                json!({"conditions": [{"type": "Complete", "status": "True"}]}),
            ),
            job(
                "report-2",
                "2026-10-06T09:55:00Z",
                json!({"conditions": [{"type": "Failed", "status": "True", "reason": "DeadlineExceeded"}]}),
            ),
        ];
        let mut e = ev("CronJob", "cronjobs", &cron, &[], &[]);
        e.related = &jobs;
        let f = explain(&e);
        assert_eq!(f[0].level, Level::Critical);
        assert!(f[0].text.contains("the last run failed"));
        assert!(has(&f, Level::Info, "schedule */5 * * * *"));
        assert!(has(&f, Level::Info, "last scheduled 2026-10-06 10:00:00"));
        assert!(has(&f, Level::Warn, "no successful run on record"));
        assert!(has(&f, Level::Warn, "concurrencyPolicy Forbid"));
        let recent: Vec<&Finding> = f.iter().filter(|x| x.text.starts_with("Job/")).collect();
        assert!(recent[0].text.starts_with("Job/report-2"), "newest first");
        assert_eq!(recent[0].target.as_ref().unwrap().plural, "jobs");

        let suspended = obj(json!({"metadata": {"name": "report"},
            "spec": {"schedule": "@daily", "suspend": true}}));
        let f = explain(&ev("CronJob", "cronjobs", &suspended, &[], &[]));
        assert_eq!(f[0].level, Level::Warn);
        assert!(f[0].text.contains("suspended"));
    }

    fn pending_pvc(class: Option<&str>) -> DynamicObject {
        let mut pvc = json!({"metadata": {"name": "data"},
            "spec": {"accessModes": ["ReadWriteOnce"],
                "resources": {"requests": {"storage": "1Gi"}}},
            "status": {"phase": "Pending"}});
        if let Some(class) = class {
            pvc["spec"]["storageClassName"] = json!(class);
        }
        obj(pvc)
    }

    fn storage_class(name: &str, mode: &str, default: bool) -> DynamicObject {
        let mut sc = json!({"metadata": {"name": name}, "provisioner": "ebs.csi.aws.com",
            "volumeBindingMode": mode});
        if default {
            sc["metadata"]["annotations"] =
                json!({"storageclass.kubernetes.io/is-default-class": "true"});
        }
        obj(sc)
    }

    fn explain_pvc_with(
        pvc: &DynamicObject,
        pods: &[DynamicObject],
        classes: Option<&[DynamicObject]>,
    ) -> Vec<Finding> {
        let mut e = ev(
            "PersistentVolumeClaim",
            "persistentvolumeclaims",
            pvc,
            pods,
            &[],
        );
        e.storage_classes = classes;
        explain(&e)
    }

    #[test]
    fn pending_pvc_names_the_missing_storage_class() {
        let classes = [storage_class("gp3", "Immediate", true)];
        let f = explain_pvc_with(&pending_pvc(Some("fast")), &[], Some(&classes));
        assert_eq!(f[0].level, Level::Critical);
        assert!(has(&f, Level::Critical, "StorageClass fast does not exist"));

        let f = explain_pvc_with(&pending_pvc(None), &[], Some(&[]));
        assert!(has(
            &f,
            Level::Critical,
            "the cluster has no default StorageClass"
        ));

        let f = explain_pvc_with(&pending_pvc(None), &[], Some(&classes));
        assert!(has(&f, Level::Info, "uses the default StorageClass gp3"));
        assert!(has(
            &f,
            Level::Warn,
            "ebs.csi.aws.com has not provisioned a volume yet"
        ));

        // Unreadable classes are unknown, never reported missing.
        let f = explain_pvc_with(&pending_pvc(Some("fast")), &[], None);
        assert!(!f.iter().any(|x| x.text.contains("does not exist")));
        assert!(has(&f, Level::Warn, "StorageClasses could not be read"));
    }

    #[test]
    fn wait_for_first_consumer_without_a_pod_is_explained() {
        let classes = [storage_class("local", "WaitForFirstConsumer", false)];
        let f = explain_pvc_with(&pending_pvc(Some("local")), &[], Some(&classes));
        assert!(has(
            &f,
            Level::Warn,
            "WaitForFirstConsumer), and no pod does"
        ));

        let pod = obj(json!({"metadata": {"name": "db-0"},
            "status": {"phase": "Pending", "conditions": [{"type": "PodScheduled",
                "status": "False", "reason": "Unschedulable", "message": "0/3 nodes are available"}]}}));
        let f = explain_pvc_with(
            &pending_pvc(Some("local")),
            std::slice::from_ref(&pod),
            Some(&classes),
        );
        assert!(has(&f, Level::Warn, "pod that uses it to be scheduled"));
        assert!(has(
            &f,
            Level::Critical,
            "not scheduled: Unschedulable: 0/3 nodes"
        ));
    }

    #[test]
    fn bound_rwo_claim_used_on_two_nodes_is_flagged() {
        let pvc = obj(json!({"metadata": {"name": "data"},
            "spec": {"accessModes": ["ReadWriteOnce"], "volumeName": "pv-1",
                "storageClassName": "gp3", "resources": {"requests": {"storage": "2Gi"}}},
            "status": {"phase": "Bound", "capacity": {"storage": "1Gi"}}}));
        let pod = |name: &str, node: &str| {
            obj(
                json!({"metadata": {"name": name}, "spec": {"nodeName": node},
                "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]}}),
            )
        };
        let pods = [pod("a", "node-1"), pod("b", "node-2")];
        let f = explain_pvc_with(&pvc, &pods, None);
        assert_eq!(f[0].level, Level::Good);
        assert!(has(
            &f,
            Level::Info,
            "volume pv-1 · 1Gi · ReadWriteOnce · class gp3"
        ));
        assert!(has(&f, Level::Warn, "requested 2Gi, capacity is still 1Gi"));
        assert!(has(
            &f,
            Level::Critical,
            "used by pods on 2 nodes (node-1, node-2)"
        ));
        assert!(
            f.iter()
                .any(|x| x.text.starts_with("Pod/a") && x.target.is_some())
        );
    }

    #[test]
    fn node_reports_cordon_taints_capacity_and_unhealthy_pods() {
        let node = obj(json!({"metadata": {"name": "worker"},
            "spec": {"unschedulable": true, "taints": [
                {"key": "node.kubernetes.io/unschedulable", "effect": "NoSchedule"},
                {"key": "node.kubernetes.io/disk-pressure", "effect": "NoSchedule"},
                {"key": "gpu", "value": "true", "effect": "NoSchedule"}]},
            "status": {"allocatable": {"pods": "2"}, "conditions": [
                {"type": "Ready", "status": "False", "reason": "KubeletNotReady",
                 "lastTransitionTime": "2026-10-06T09:00:00Z"}]}}));
        let pod = |name: &str, ready: &str| {
            obj(json!({"metadata": {"name": name, "namespace": "default"},
                "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": ready}]}}))
        };
        let pods = [pod("ok", "True"), pod("stuck", "False")];
        let f = explain(&ev("Node", "nodes", &node, &pods, &[]));
        assert_eq!(
            f[0].text,
            "Node/worker is NotReady since 2026-10-06 09:00:00"
        );
        assert_eq!(f[0].level, Level::Critical);
        assert!(has(&f, Level::Warn, "cordoned"));
        assert!(
            !f.iter()
                .any(|x| x.text.contains("node.kubernetes.io/unschedulable"))
        );
        assert!(has(
            &f,
            Level::Warn,
            "taint node.kubernetes.io/disk-pressure:NoSchedule"
        ));
        assert!(has(&f, Level::Info, "taint gpu=true:NoSchedule"));
        assert!(has(&f, Level::Critical, "pod capacity is full (2/2 pods)"));
        assert!(f.iter().any(|x| x.text.starts_with("Pod/stuck")));
        assert!(!f.iter().any(|x| x.text.starts_with("Pod/ok")));
    }

    #[test]
    fn unhealthy_pods_on_a_node_are_capped() {
        let node = obj(json!({"metadata": {"name": "worker"},
            "status": {"conditions": [{"type": "Ready", "status": "True"}]}}));
        let pods: Vec<DynamicObject> = (0..12)
            .map(|i| {
                obj(json!({"metadata": {"name": format!("p{i:02}")},
                "status": {"phase": "Pending"}}))
            })
            .collect();
        let f = explain(&ev("Node", "nodes", &node, &pods, &[]));
        assert_eq!(f.iter().filter(|x| x.text.starts_with("Pod/")).count(), 10);
        assert!(has(&f, Level::Info, "… and 2 more"));
    }

    #[test]
    fn on_failure_restarts_count_against_the_backoff_limit() {
        let job = obj(json!({"metadata": {"name": "sync"},
            "spec": {"backoffLimit": 6, "template": {"spec": {"restartPolicy": "OnFailure"}}},
            "status": {"active": 1}}));
        let pod = obj(json!({"metadata": {"name": "sync-x"},
            "status": {"phase": "Running", "containerStatuses": [{"name": "app", "ready": false,
                "restartCount": 3, "state": {"waiting": {"reason": "CrashLoopBackOff"}}}]}}));
        let f = explain(&ev("Job", "jobs", &job, std::slice::from_ref(&pod), &[]));
        assert_eq!(f[0].text, "Job/sync is retrying after failures");
        assert!(has(
            &f,
            Level::Warn,
            "3 of 6 allowed failures used (backoffLimit): 0 failed pods, 3 container restarts"
        ));

        // Failed pods and restarts are separate limits, and a failed pod's
        // restarts are already in `status.failed`.
        let job = obj(json!({"metadata": {"name": "sync"},
            "spec": {"backoffLimit": 4, "template": {"spec": {"restartPolicy": "OnFailure"}}},
            "status": {"active": 1, "failed": 2}}));
        let restarted = |name: &str, phase: &str, init: i64, main: i64| {
            obj(
                json!({"metadata": {"name": name}, "status": {"phase": phase,
                "initContainerStatuses": [{"name": "setup", "restartCount": init}],
                "containerStatuses": [{"name": "app", "ready": false, "restartCount": main}]}}),
            )
        };
        let pods = [
            restarted("gone", "Failed", 0, 5),
            restarted("live", "Running", 1, 2),
        ];
        let f = explain(&ev("Job", "jobs", &job, &pods, &[]));
        assert!(has(
            &f,
            Level::Warn,
            "3 of 4 allowed failures used (backoffLimit): 2 failed pods, 3 container restarts"
        ));
    }

    #[test]
    fn unlisted_evidence_is_unknown_not_empty() {
        let cron = obj(json!({"metadata": {"name": "report"}, "spec": {"schedule": "@daily"}}));
        let mut e = ev("CronJob", "cronjobs", &cron, &[], &[]);
        e.related_listed = false;
        let f = explain(&e);
        assert!(f[0].text.contains("its Jobs could not be listed"));
        assert!(!f.iter().any(|x| x.text.contains("no runs on record")));

        let classes = [storage_class("local", "WaitForFirstConsumer", false)];
        let pvc = pending_pvc(Some("local"));
        let mut e = ev(
            "PersistentVolumeClaim",
            "persistentvolumeclaims",
            &pvc,
            &[],
            &[],
        );
        e.storage_classes = Some(&classes);
        e.pods_listed = false;
        let f = explain(&e);
        assert!(has(
            &f,
            Level::Warn,
            "pods could not be listed to check for one"
        ));
        assert!(!f.iter().any(|x| x.text.contains("and no pod does")));

        let node = obj(json!({"metadata": {"name": "worker"},
            "status": {"allocatable": {"pods": "110"},
                "conditions": [{"type": "Ready", "status": "True"}]}}));
        let mut e = ev("Node", "nodes", &node, &[], &[]);
        e.pods_listed = false;
        assert!(!explain(&e).iter().any(|x| x.text.contains("pods")));
    }

    #[test]
    fn a_scheduled_consumer_moves_the_blame_to_provisioning() {
        let classes = [storage_class("local", "WaitForFirstConsumer", false)];
        let pod = obj(
            json!({"metadata": {"name": "db-0"}, "spec": {"nodeName": "node-1"},
            "status": {"phase": "Pending"}}),
        );
        let f = explain_pvc_with(
            &pending_pvc(Some("local")),
            std::slice::from_ref(&pod),
            Some(&classes),
        );
        assert!(has(
            &f,
            Level::Warn,
            "ebs.csi.aws.com has not provisioned a volume yet"
        ));
        assert!(!f.iter().any(|x| x.text.contains("to be scheduled")));

        let mut pvc = pending_pvc(Some("local"));
        pvc.metadata.annotations = Some(
            [(
                "volume.kubernetes.io/selected-node".to_string(),
                "node-2".to_string(),
            )]
            .into(),
        );
        let f = explain_pvc_with(&pvc, &[], Some(&classes));
        assert!(has(&f, Level::Warn, "has not provisioned a volume yet"));
        assert!(has(&f, Level::Info, "the scheduler picked node node-2"));
    }

    #[test]
    fn resize_and_attachment_checks_ignore_equal_sizes_and_finished_pods() {
        let bound = |requested: &str, capacity: &str| {
            obj(json!({"metadata": {"name": "data"},
                "spec": {"accessModes": ["ReadWriteOnce"], "volumeName": "pv-1",
                    "resources": {"requests": {"storage": requested}}},
                "status": {"phase": "Bound", "capacity": {"storage": capacity}}}))
        };
        for (requested, capacity) in [("1024Mi", "1Gi"), ("1Gi", "2Gi")] {
            let f = explain_pvc_with(&bound(requested, capacity), &[], None);
            assert!(
                !f.iter().any(|x| x.text.contains("capacity is still")),
                "{requested} {capacity}"
            );
        }
        let pod = |name: &str, node: &str, phase: &str| {
            obj(
                json!({"metadata": {"name": name}, "spec": {"nodeName": node},
                "status": {"phase": phase}}),
            )
        };
        let pods = [
            pod("old", "node-1", "Succeeded"),
            pod("new", "node-2", "Running"),
        ];
        let f = explain_pvc_with(&bound("1Gi", "1Gi"), &pods, None);
        assert!(
            !f.iter()
                .any(|x| x.text.contains("only one node can attach it"))
        );
    }

    #[test]
    fn a_ready_node_says_since_when() {
        let node = obj(json!({"metadata": {"name": "worker"},
            "status": {"conditions": [{"type": "Ready", "status": "True",
                "lastTransitionTime": "2026-10-01T08:00:00Z"}]}}));
        let f = explain(&ev("Node", "nodes", &node, &[], &[]));
        assert_eq!(f[0].text, "Node/worker is Ready since 2026-10-01 08:00:00");
    }

    #[test]
    fn omitted_spec_replicas_defaults_to_one() {
        let unready = obj(json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web"},
            "spec": {},
            "status": {}
        }));
        let f = explain(&ev("Deployment", "deployments", &unready, &[], &[]));
        assert_eq!(f[0].level, Level::Critical);
        assert!(f[0].text.contains("unavailable"), "{}", f[0].text);
        assert!(has(&f, Level::Critical, "desired 1 → updated 0 → ready 0"));

        let ready = obj(json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web"},
            "spec": {},
            "status": {"readyReplicas": 1, "updatedReplicas": 1, "availableReplicas": 1, "replicas": 1}
        }));
        let f = explain(&ev("Deployment", "deployments", &ready, &[], &[]));
        assert_eq!(f[0].level, Level::Good);
        assert!(f[0].text.contains("healthy"), "{}", f[0].text);
    }

    #[test]
    fn init_container_failures_are_reported_and_completed_init_is_quiet() {
        let broken = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web-0"},
            "status": {
                "phase": "Pending",
                "conditions": [{"type": "Ready", "status": "False"}],
                "initContainerStatuses": [{
                    "name": "migrate", "ready": false, "restartCount": 4,
                    "state": {"waiting": {"reason": "CrashLoopBackOff"}},
                    "lastState": {"terminated": {"reason": "OOMKilled", "exitCode": 137}}
                }],
                "containerStatuses": [{
                    "name": "app", "ready": false, "restartCount": 0,
                    "state": {"waiting": {"reason": "PodInitializing"}}
                }]
            }
        }));
        let f = explain(&ev("Pod", "pods", &broken, &[], &[]));
        assert_eq!(f[0].level, Level::Critical);
        assert!(f[0].text.contains("Init:CrashLoopBackOff"), "{}", f[0].text);
        assert!(has(
            &f,
            Level::Critical,
            "init migrate: CrashLoopBackOff (last: OOMKilled, exit 137, 4 restarts)"
        ));

        let healthy = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web-1"},
            "status": {
                "phase": "Running",
                "conditions": [{"type": "Ready", "status": "True"}],
                "initContainerStatuses": [{
                    "name": "migrate", "ready": false, "restartCount": 0,
                    "state": {"terminated": {"reason": "Completed", "exitCode": 0}}
                }],
                "containerStatuses": [{
                    "name": "app", "ready": true, "restartCount": 0,
                    "state": {"running": {}}
                }]
            }
        }));
        let f = explain(&ev("Pod", "pods", &healthy, &[], &[]));
        assert_eq!(f[0].level, Level::Good);
        assert!(has(&f, Level::Info, "all containers ready"));
    }

    #[test]
    fn events_sort_and_format_using_parsed_timestamps() {
        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p"},
            "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}],
                       "containerStatuses": [{"name": "c", "ready": true, "state": {"running": {}}}]}
        }));
        // Fractional seconds beat whole seconds ('.' < 'Z' in ASCII broke string sort),
        // and +02:00 offset is older than 14:00:00Z despite "15:" > "14:".
        let e_offset_older = obj(json!({
            "type": "Warning", "reason": "OffsetOld", "message": "13:00 UTC",
            "lastTimestamp": "2026-01-01T15:00:00+02:00"
        }));
        let e_whole = obj(json!({
            "type": "Warning", "reason": "Whole", "message": "14:03:00 UTC",
            "lastTimestamp": "2026-01-01T14:03:00Z"
        }));
        let e_frac_newer = obj(json!({
            "type": "Warning", "reason": "FracNew", "message": "14:03:00.5 UTC",
            "lastTimestamp": "2026-01-01T14:03:00.500Z"
        }));
        let events = [e_offset_older, e_whole, e_frac_newer];
        let f = explain(&ev("Pod", "pods", &pod, &[], &events));
        let ev_lines: Vec<_> = f.iter().filter(|x| x.level == Level::Evidence).collect();
        assert_eq!(ev_lines.len(), 3);
        assert!(
            ev_lines[0].text.starts_with("14:03:00  FracNew:"),
            "{:?}",
            ev_lines
        );
        assert!(
            ev_lines[1].text.starts_with("14:03:00  Whole:"),
            "{:?}",
            ev_lines
        );
        assert!(
            ev_lines[2].text.starts_with("13:00:00  OffsetOld:"),
            "{:?}",
            ev_lines
        );
        assert_eq!(
            short_datetime("2026-10-06T12:00:05+02:00"),
            "2026-10-06 10:00:05"
        );
    }

    // ----- services unit tests ---------------------------------------------

    #[test]
    fn service_healthy_with_endpoint_slices_and_matching_ports() {
        let svc = obj(json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "api", "namespace": "prod"},
            "spec": {
                "type": "ClusterIP",
                "selector": {"app": "api"},
                "ports": [{"name": "http", "port": 80, "targetPort": "http", "protocol": "TCP"}]
            }
        }));
        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "api-0", "namespace": "prod"},
            "spec": {"containers": [{"name": "app", "ports": [{"name": "http", "containerPort": 8080}]}]},
            "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}],
                "containerStatuses": [{"name": "app", "ready": true, "state": {"running": {}}}]}
        }));
        let slice = obj(json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
            "metadata": {"name": "api-abc", "namespace": "prod"},
            "endpoints": [{"addresses": ["10.0.0.1"], "conditions": {"ready": true}}]
        }));
        let extra = ExtraEvidence {
            endpoint_slices: Some(Listed::Items(vec![slice])),
            ..Default::default()
        };
        let f = explain(&ev_extra(
            "Service",
            "services",
            &svc,
            std::slice::from_ref(&pod),
            &extra,
        ));
        assert_eq!(f[0].level, Level::Good);
        assert!(f[0].text.contains("is healthy (1 ready endpoints)"));
        assert!(has(
            &f,
            Level::Info,
            "selector app=api matches 1 pods (1 ready)"
        ));
        let pod_finding = f.iter().find(|x| x.text.starts_with("Pod/api-0")).unwrap();
        assert_eq!(
            pod_finding.target.as_ref().unwrap(),
            &Target {
                plural: "pods".into(),
                namespace: Some("prod".into()),
                name: "api-0".into()
            }
        );
    }

    #[test]
    fn service_flags_zero_pods_target_port_mismatch_and_unready_endpoints() {
        // Zero pods & zero endpoints.
        let svc = obj(json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "api", "namespace": "prod"},
            "spec": {"selector": {"app": "missing"}, "ports": [{"port": 80, "targetPort": 8080}]}
        }));
        let extra = ExtraEvidence {
            endpoint_slices: Some(Listed::Items(Vec::new())),
            endpoints: Some(Lookup::NotFound),
            ..Default::default()
        };
        let f = explain(&ev_extra("Service", "services", &svc, &[], &extra));
        assert_eq!(f[0].level, Level::Critical);
        assert!(has(
            &f,
            Level::Critical,
            "selector app=missing matches 0 pods"
        ));
        assert!(has(&f, Level::Critical, "0 ready endpoints"));

        // Named & numeric targetPort mismatches + unready endpoints + unready pod drill target.
        let svc = obj(json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "web", "namespace": "prod"},
            "spec": {
                "type": "LoadBalancer",
                "selector": {"app": "web"},
                "ports": [
                    {"name": "http", "port": 80, "targetPort": "wrong-name"},
                    {"name": "metrics", "port": 9090, "targetPort": 9999}
                ]
            }
        }));
        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web-0", "namespace": "prod"},
            "spec": {"containers": [{"name": "web", "ports": [{"name": "http", "containerPort": 8080}]}]},
            "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "False"}],
                "containerStatuses": [{"name": "web", "ready": false, "state": {"running": {}}}]}
        }));
        let ep = obj(json!({
            "apiVersion": "v1", "kind": "Endpoints",
            "metadata": {"name": "web", "namespace": "prod"},
            "subsets": [{"notReadyAddresses": [{"ip": "10.0.0.2"}]}]
        }));
        let extra = ExtraEvidence {
            endpoint_slices: Some(Listed::Unavailable("forbidden (RBAC)".into())),
            endpoints: Some(Lookup::Found(ep)),
            ..Default::default()
        };
        let f = explain(&ev_extra(
            "Service",
            "services",
            &svc,
            std::slice::from_ref(&pod),
            &extra,
        ));
        assert_eq!(f[0].level, Level::Critical);
        assert!(has(
            &f,
            Level::Warn,
            "LoadBalancer has no ingress IP or hostname assigned yet"
        ));
        assert!(has(&f, Level::Critical, "0 ready endpoints (1 not ready)"));
        assert!(has(
            &f,
            Level::Critical,
            "targetPort \"wrong-name\" does not match any container port name"
        ));
        assert!(has(
            &f,
            Level::Warn,
            "targetPort 9999 does not match any declared containerPort (8080/TCP)"
        ));
        assert!(
            f.iter()
                .any(|x| x.text.starts_with("Pod/web-0") && x.target.is_some())
        );
    }

    #[test]
    fn service_external_name_and_rbac_unknown_are_handled_honestly() {
        let ext = obj(json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "db", "namespace": "prod"},
            "spec": {"type": "ExternalName", "externalName": "db.example.com"}
        }));
        let f = explain(&ev("Service", "services", &ext, &[], &[]));
        assert_eq!(f[0].level, Level::Good);
        assert!(has(&f, Level::Info, "ExternalName → db.example.com"));

        let svc = obj(json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "api", "namespace": "prod"},
            "spec": {"selector": {"app": "api"}}
        }));
        let extra = ExtraEvidence {
            endpoint_slices: Some(Listed::Unavailable("forbidden (RBAC)".into())),
            endpoints: Some(Lookup::Unknown("forbidden (RBAC)".into())),
            ..Default::default()
        };
        let mut e = ev_extra("Service", "services", &svc, &[], &extra);
        e.pods_listed = false;
        let f = explain(&e);
        assert_eq!(f[0].level, Level::Warn);
        assert!(has(&f, Level::Warn, "could not be listed"));
        assert!(has(&f, Level::Warn, "endpoints could not be read"));
        assert!(!f.iter().any(|x| x.text.contains("matches 0 pods")));
        assert!(!f.iter().any(|x| x.text.contains("0 ready endpoints")));
    }

    // ----- ingress unit tests ----------------------------------------------

    #[test]
    fn ingress_checks_class_backends_ports_tls_and_address() {
        let server_pem = include_bytes!("../tests/fixtures/tls/server.pem");
        let server_key = include_bytes!("../tests/fixtures/tls/server.key");
        let tls_sec = obj(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "web-tls", "namespace": "prod"},
            "type": "kubernetes.io/tls",
            "data": {
                "tls.crt": BASE64.encode(server_pem),
                "tls.key": BASE64.encode(server_key)
            }
        }));
        let ic = obj(json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "IngressClass",
            "metadata": {"name": "nginx"},
            "spec": {"controller": "k8s.io/ingress-nginx"}
        }));
        let svc = obj(json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "web", "namespace": "prod"},
            "spec": {"ports": [{"name": "http", "port": 80}]}
        }));
        let ing = obj(json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
            "metadata": {"name": "web", "namespace": "prod"},
            "spec": {
                "ingressClassName": "nginx",
                "tls": [{"hosts": ["web.example.com"], "secretName": "web-tls"}],
                "rules": [{"host": "web.example.com", "http": {"paths": [{
                    "path": "/", "pathType": "Prefix",
                    "backend": {"service": {"name": "web", "port": {"number": 80}}}
                }]}}]
            },
            "status": {"loadBalancer": {"ingress": [{"ip": "203.0.113.10"}]}}
        }));
        let mut extra = ExtraEvidence {
            now: Some("2025-01-01T00:00:00Z".parse().unwrap()),
            ingress_classes: Some(vec![ic]),
            ..Default::default()
        };
        extra
            .services
            .insert(("prod".into(), "web".into()), Lookup::Found(svc.clone()));
        extra.service_endpoints.insert(
            ("prod".into(), "web".into()),
            EndpointSummary::Counts {
                ready: 2,
                unready: 0,
            },
        );
        extra.secrets.insert(
            ("prod".into(), "web-tls".into()),
            Lookup::Found(tls_sec.clone()),
        );

        let f = explain(&ev_extra("Ingress", "ingresses", &ing, &[], &extra));
        assert_eq!(f[0].level, Level::Good, "{:?}", texts(&f));
        assert!(f.iter().any(|x| {
            x.text.contains("Service/web")
                && x.target.as_ref().is_some_and(|t| t.plural == "services")
        }));
        assert!(f.iter().any(|x| {
            x.text.contains("TLS Secret/web-tls")
                && x.target.as_ref().is_some_and(|t| t.plural == "secrets")
        }));

        // Missing class, missing backend port, 0 endpoints, expired TLS cert.
        let mut broken = ExtraEvidence {
            now: Some("2121-01-01T00:00:00Z".parse().unwrap()),
            ingress_classes: Some(Vec::new()),
            ..Default::default()
        };
        broken
            .services
            .insert(("prod".into(), "web".into()), Lookup::Found(svc));
        broken.service_endpoints.insert(
            ("prod".into(), "web".into()),
            EndpointSummary::Counts {
                ready: 0,
                unready: 1,
            },
        );
        broken
            .secrets
            .insert(("prod".into(), "web-tls".into()), Lookup::Found(tls_sec));
        let mut bad_ing = ing.clone();
        bad_ing.data["spec"]["rules"][0]["http"]["paths"][0]["backend"]["service"]["port"]["number"] =
            json!(8080);
        bad_ing.data["status"] = json!({});
        let f = explain(&ev_extra("Ingress", "ingresses", &bad_ing, &[], &broken));
        assert_eq!(f[0].level, Level::Critical);
        assert!(has(
            &f,
            Level::Critical,
            "IngressClass nginx does not exist"
        ));
        assert!(has(
            &f,
            Level::Warn,
            "no load balancer address assigned yet"
        ));
        assert!(has(
            &f,
            Level::Critical,
            "Service/web has 0 ready endpoints (1 not ready)"
        ));
        assert!(has(&f, Level::Critical, "does not expose port 8080"));
        assert!(has(&f, Level::Critical, "certificate expired at"));

        // Unreadable IngressClasses / Services / Secrets never falsely report missing.
        let mut rbac = ExtraEvidence {
            ingress_classes: None,
            ..Default::default()
        };
        rbac.services.insert(
            ("prod".into(), "web".into()),
            Lookup::Unknown("forbidden (RBAC)".into()),
        );
        rbac.secrets.insert(
            ("prod".into(), "web-tls".into()),
            Lookup::Unknown("forbidden (RBAC)".into()),
        );
        let f = explain(&ev_extra("Ingress", "ingresses", &ing, &[], &rbac));
        assert_eq!(f[0].level, Level::Warn);
        assert!(!f.iter().any(|x| x.text.contains("does not exist")));
        assert!(has(&f, Level::Warn, "IngressClasses could not be listed"));
        assert!(has(
            &f,
            Level::Warn,
            "Service/web could not be read (forbidden (RBAC))"
        ));
        assert!(has(
            &f,
            Level::Warn,
            "TLS Secret/web-tls could not be read (forbidden (RBAC))"
        ));
    }

    // ----- httproute unit tests --------------------------------------------

    #[test]
    fn httproute_checks_parent_conditions_gateways_and_backends() {
        let route = obj(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "HTTPRoute",
            "metadata": {"name": "api-route", "namespace": "apps"},
            "spec": {
                "parentRefs": [{"name": "edge", "namespace": "infra", "sectionName": "https"}],
                "rules": [{"backendRefs": [{"name": "api", "port": 8080}]}]
            },
            "status": {
                "parents": [{
                    "parentRef": {"name": "edge", "namespace": "infra", "sectionName": "https"},
                    "controllerName": "example.io/gw",
                    "conditions": [
                        {"type": "Accepted", "status": "True", "reason": "Accepted"},
                        {"type": "ResolvedRefs", "status": "False", "reason": "BackendNotFound",
                         "message": "Service apps/api not found"},
                        {"type": "PartiallyInvalid", "status": "True", "reason": "UnsupportedValue",
                         "message": "header filter ignored"}
                    ]
                }]
            }
        }));
        let gw = obj(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "Gateway",
            "metadata": {"name": "edge", "namespace": "infra"},
            "status": {"conditions": [
                {"type": "Accepted", "status": "True"},
                {"type": "Programmed", "status": "False", "reason": "AddressNotAssigned",
                 "message": "waiting for load balancer"}
            ]}
        }));
        let mut extra = ExtraEvidence::default();
        extra
            .gateways
            .insert(("infra".into(), "edge".into()), Lookup::Found(gw));
        extra
            .services
            .insert(("apps".into(), "api".into()), Lookup::NotFound);

        let f = explain(&ev_extra("HTTPRoute", "httproutes", &route, &[], &extra));
        assert_eq!(f[0].level, Level::Critical);
        assert!(has(
            &f,
            Level::Critical,
            "ResolvedRefs=False: BackendNotFound"
        ));
        assert!(has(&f, Level::Warn, "PartiallyInvalid: UnsupportedValue"));
        assert!(has(
            &f,
            Level::Critical,
            "Gateway/infra/edge Programmed=False"
        ));
        assert!(has(&f, Level::Critical, "Service/api does not exist"));
        assert!(f.iter().any(|x| {
            x.text.contains("Gateway/infra/edge")
                && x.target
                    .as_ref()
                    .is_some_and(|t| t.plural == "gateways.gateway.networking.k8s.io")
        }));
        assert!(f.iter().any(|x| {
            x.text.contains("Service/api")
                && x.target.as_ref().is_some_and(|t| t.plural == "services")
        }));
    }

    // ----- hpa unit tests --------------------------------------------------

    #[test]
    fn hpa_flags_pinned_max_metric_errors_and_scale_target() {
        let hpa = obj(json!({
            "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "api-hpa", "namespace": "prod"},
            "spec": {
                "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "api"},
                "minReplicas": 2, "maxReplicas": 10
            },
            "status": {
                "currentReplicas": 10, "desiredReplicas": 10,
                "conditions": [
                    {"type": "AbleToScale", "status": "True"},
                    {"type": "ScalingActive", "status": "False", "reason": "FailedGetResourceMetric",
                     "message": "unable to get metrics for resource cpu"},
                    {"type": "ScalingLimited", "status": "True", "reason": "TooManyReplicas",
                     "message": "the desired replica count is more than the maximum replica count"}
                ]
            }
        }));
        let deploy = obj(json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "api", "namespace": "prod"},
            "spec": {"replicas": 10},
            "status": {"readyReplicas": 10}
        }));
        let extra = ExtraEvidence {
            scale_target: Some((Some("deployments.apps".into()), Lookup::Found(deploy))),
            ..Default::default()
        };
        let f = explain(&ev_extra(
            "HorizontalPodAutoscaler",
            "horizontalpodautoscalers",
            &hpa,
            &[],
            &extra,
        ));
        assert_eq!(f[0].level, Level::Critical);
        assert!(has(&f, Level::Warn, "pinned at maxReplicas (10)"));
        assert!(has(
            &f,
            Level::Critical,
            "ScalingActive: FailedGetResourceMetric"
        ));
        assert!(has(&f, Level::Warn, "ScalingLimited: TooManyReplicas"));
        let target_line = f
            .iter()
            .find(|x| x.text.contains("Deployment/api"))
            .unwrap();
        assert_eq!(
            target_line.target.as_ref().unwrap(),
            &Target {
                plural: "deployments.apps".into(),
                namespace: Some("prod".into()),
                name: "api".into()
            }
        );

        // Missing scaleTargetRef -> Critical; RBAC denied -> Warn.
        let missing = ExtraEvidence {
            scale_target: Some((Some("deployments.apps".into()), Lookup::NotFound)),
            ..Default::default()
        };
        let f = explain(&ev_extra(
            "HorizontalPodAutoscaler",
            "horizontalpodautoscalers",
            &hpa,
            &[],
            &missing,
        ));
        assert!(has(
            &f,
            Level::Critical,
            "scaleTargetRef Deployment/api does not exist"
        ));
    }

    // ----- pdb unit tests --------------------------------------------------

    #[test]
    fn pdb_flags_zero_disruptions_empty_selector_and_unhealthy_pods() {
        let pdb = obj(json!({
            "apiVersion": "policy/v1", "kind": "PodDisruptionBudget",
            "metadata": {"name": "api-pdb", "namespace": "prod"},
            "spec": {"minAvailable": 2},
            "status": {"disruptionsAllowed": 0, "currentHealthy": 1, "desiredHealthy": 2, "expectedPods": 2}
        }));
        let bad_pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "api-1", "namespace": "prod"},
            "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "False"}],
                "containerStatuses": [{"name": "api", "ready": false, "restartCount": 3,
                    "state": {"waiting": {"reason": "CrashLoopBackOff"}}}]}
        }));
        let f = explain(&ev(
            "PodDisruptionBudget",
            "poddisruptionbudgets",
            &pdb,
            std::slice::from_ref(&bad_pod),
            &[],
        ));
        assert_eq!(f[0].level, Level::Critical);
        assert!(has(
            &f,
            Level::Critical,
            "currentHealthy (1) is below desiredHealthy (2)"
        ));
        assert!(has(
            &f,
            Level::Critical,
            "0 disruptions allowed — blocking node drains"
        ));
        assert!(
            f.iter()
                .any(|x| x.text.starts_with("Pod/api-1") && x.target.is_some())
        );

        // Tight budget (all healthy, but disruptionsAllowed == 0) -> Warn blocking drains.
        let tight = obj(json!({
            "apiVersion": "policy/v1", "kind": "PodDisruptionBudget",
            "metadata": {"name": "singleton", "namespace": "prod"},
            "spec": {"minAvailable": 1},
            "status": {"disruptionsAllowed": 0, "currentHealthy": 1, "desiredHealthy": 1, "expectedPods": 1}
        }));
        let f = explain(&ev(
            "PodDisruptionBudget",
            "poddisruptionbudgets",
            &tight,
            &[],
            &[],
        ));
        assert_eq!(f[0].level, Level::Warn);
        assert!(has(
            &f,
            Level::Warn,
            "0 disruptions allowed — blocks node drains"
        ));

        // Selector matching no pods (expectedPods == 0) -> Warn, not blocking-drains Critical.
        let empty = obj(json!({
            "apiVersion": "policy/v1", "kind": "PodDisruptionBudget",
            "metadata": {"name": "orphan", "namespace": "prod"},
            "spec": {"maxUnavailable": 1},
            "status": {"disruptionsAllowed": 0, "currentHealthy": 0, "desiredHealthy": 0, "expectedPods": 0}
        }));
        let f = explain(&ev(
            "PodDisruptionBudget",
            "poddisruptionbudgets",
            &empty,
            &[],
            &[],
        ));
        assert_eq!(f[0].level, Level::Warn);
        assert!(has(
            &f,
            Level::Warn,
            "expectedPods is 0 (selector matches no pods)"
        ));
        assert!(!f.iter().any(|x| x.text.contains("blocking node drains")));
    }

    // ----- cert-manager certificate unit tests -----------------------------

    #[test]
    fn certificate_traces_issuer_secret_expiry_and_acme_chain() {
        let cert = obj(json!({
            "apiVersion": "cert-manager.io/v1", "kind": "Certificate",
            "metadata": {"name": "web-cert", "namespace": "prod", "uid": "cert-uid"},
            "spec": {
                "secretName": "web-tls",
                "issuerRef": {"name": "letsencrypt", "kind": "ClusterIssuer"}
            },
            "status": {
                "notAfter": "2026-01-01T00:00:00Z",
                "failedIssuanceAttempts": 2,
                "lastFailureTime": "2026-01-02T10:00:00Z",
                "conditions": [
                    {"type": "Ready", "status": "False", "reason": "Issuing",
                     "message": "Issuing certificate as Secret does not exist"},
                    {"type": "Issuing", "status": "True", "reason": "Issuing",
                     "message": "Waiting for CertificateRequest"}
                ]
            }
        }));
        let issuer = obj(json!({
            "apiVersion": "cert-manager.io/v1", "kind": "ClusterIssuer",
            "metadata": {"name": "letsencrypt"},
            "status": {"conditions": [{"type": "Ready", "status": "True"}]}
        }));
        let cr = obj(json!({
            "apiVersion": "cert-manager.io/v1", "kind": "CertificateRequest",
            "metadata": {
                "name": "web-cert-1", "namespace": "prod", "uid": "cr-uid",
                "annotations": {"cert-manager.io/certificate-revision": "1"},
                "ownerReferences": [{"apiVersion": "cert-manager.io/v1", "kind": "Certificate",
                    "name": "web-cert", "uid": "cert-uid"}]
            },
            "status": {"conditions": [
                {"type": "Ready", "status": "False", "reason": "Pending", "message": "Waiting on order"}
            ]}
        }));
        let order = obj(json!({
            "apiVersion": "acme.cert-manager.io/v1", "kind": "Order",
            "metadata": {
                "name": "web-cert-1-ord", "namespace": "prod", "uid": "order-uid",
                "ownerReferences": [{"apiVersion": "cert-manager.io/v1", "kind": "CertificateRequest",
                    "name": "web-cert-1", "uid": "cr-uid"}]
            },
            "status": {"state": "pending", "reason": "Waiting for challenges"}
        }));
        let challenge = obj(json!({
            "apiVersion": "acme.cert-manager.io/v1", "kind": "Challenge",
            "metadata": {
                "name": "web-cert-1-ch", "namespace": "prod", "uid": "ch-uid",
                "ownerReferences": [{"apiVersion": "acme.cert-manager.io/v1", "kind": "Order",
                    "name": "web-cert-1-ord", "uid": "order-uid"}]
            },
            "spec": {"type": "HTTP-01", "dnsName": "web.example.com"},
            "status": {"state": "invalid", "reason": "wrong status code '404', expected '200'"}
        }));

        let mut extra = ExtraEvidence {
            now: Some("2026-01-03T00:00:00Z".parse().unwrap()),
            issuer: Some((
                Some("clusterissuers.cert-manager.io".into()),
                Lookup::Found(issuer),
            )),
            certificate_requests: Some(Listed::Items(vec![cr])),
            orders: Some(Listed::Items(vec![order])),
            challenges: Some(Listed::Items(vec![challenge])),
            ..Default::default()
        };
        extra
            .secrets
            .insert(("prod".into(), "web-tls".into()), Lookup::NotFound);

        let f = explain(&ev_extra("Certificate", "certificates", &cert, &[], &extra));
        assert_eq!(f[0].level, Level::Critical);
        assert!(f[0].text.contains("expired"));
        assert!(has(
            &f,
            Level::Critical,
            "target Secret/web-tls does not exist"
        ));
        assert!(has(&f, Level::Info, "ClusterIssuer/letsencrypt is Ready"));
        assert!(has(&f, Level::Critical, "CertificateRequest/web-cert-1"));
        assert!(has(&f, Level::Warn, "Order/web-cert-1-ord"));
        assert!(has(
            &f,
            Level::Critical,
            "Challenge/web-cert-1-ch (HTTP-01 web.example.com)  invalid: wrong status code '404'"
        ));
        assert!(f.iter().any(|x| {
            x.target
                .as_ref()
                .is_some_and(|t| t.plural == "challenges.acme.cert-manager.io")
        }));
    }

    // ----- external-secrets ExternalSecret unit tests ----------------------

    #[test]
    fn external_secret_reports_sync_error_store_health_and_secret_status() {
        let es = obj(json!({
            "apiVersion": "external-secrets.io/v1", "kind": "ExternalSecret",
            "metadata": {"name": "db-creds", "namespace": "prod"},
            "spec": {
                "refreshInterval": "15m",
                "secretStoreRef": {"name": "vault-backend", "kind": "ClusterSecretStore"},
                "target": {"name": "db-secret"}
            },
            "status": {
                "conditions": [{
                    "type": "Ready", "status": "False", "reason": "SecretSyncedError",
                    "message": "could not get secret data from provider: permission denied"
                }]
            }
        }));
        let store = obj(json!({
            "apiVersion": "external-secrets.io/v1", "kind": "ClusterSecretStore",
            "metadata": {"name": "vault-backend"},
            "status": {"conditions": [{
                "type": "Ready", "status": "False", "reason": "InvalidProviderConfig",
                "message": "vault token expired"
            }]}
        }));
        let secret = obj(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "db-secret", "namespace": "prod"},
            "data": {"password": "c3VwZXItc2VjcmV0LXZhbHVl"}
        }));
        let mut extra = ExtraEvidence::default();
        extra.secret_stores.insert(
            (
                "ClusterSecretStore".into(),
                "".into(),
                "vault-backend".into(),
            ),
            (
                Some("clustersecretstores.external-secrets.io".into()),
                Lookup::Found(store),
            ),
        );
        extra
            .secrets
            .insert(("prod".into(), "db-secret".into()), Lookup::Found(secret));

        let f = explain(&ev_extra(
            "ExternalSecret",
            "externalsecrets",
            &es,
            &[],
            &extra,
        ));
        let all = texts(&f).join("\n");
        assert_eq!(f[0].level, Level::Critical);
        assert!(f[0].text.contains("failed to sync"));
        assert!(has(&f, Level::Critical, "SecretSyncedError"));
        assert!(has(&f, Level::Info, "refreshInterval 15m · never synced"));
        assert!(has(
            &f,
            Level::Critical,
            "ClusterSecretStore/vault-backend Ready=False: InvalidProviderConfig: vault token expired"
        ));
        assert!(has(
            &f,
            Level::Info,
            "target Secret/db-secret exists (1 keys)"
        ));
        // Never leak secret data values.
        assert!(!all.contains("c3VwZXItc2VjcmV0LXZhbHVl"));
        assert!(!all.contains("super-secret-value"));
        assert!(f.iter().any(|x| {
            x.target
                .as_ref()
                .is_some_and(|t| t.plural == "clustersecretstores.external-secrets.io")
        }));
    }

    #[test]
    fn new_analyzers_handle_untrusted_malformed_json_without_panicking() {
        let malformed = obj(json!({
            "metadata": {"name": "weird", "namespace": "default"},
            "spec": "not-an-object",
            "status": 42
        }));
        for (kind, plural) in [
            ("Service", "services"),
            ("Ingress", "ingresses"),
            ("HTTPRoute", "httproutes"),
            ("HorizontalPodAutoscaler", "horizontalpodautoscalers"),
            ("PodDisruptionBudget", "poddisruptionbudgets"),
            ("Certificate", "certificates"),
            ("ExternalSecret", "externalsecrets"),
        ] {
            let f = explain(&ev(kind, plural, &malformed, &[], &[]));
            assert!(!f.is_empty(), "{kind} must produce at least a headline");
        }
    }
}
