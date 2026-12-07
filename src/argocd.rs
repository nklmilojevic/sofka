use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use k8s_openapi::jiff::Timestamp;
use kube::core::DynamicObject;
use serde_json::Value;

use crate::columns::humanize;
use crate::explain::{Finding, Level, Target};

pub const AUTOMATED_STASH: &str = "sofka.io/argocd-automated";

// Argo's `annotation` tracking method stamps every managed object with
// `<app>:<group>/<kind>:<namespace>/<name>`.
const TRACKING_ANNOTATION: &str = "argocd.argoproj.io/tracking-id";

// Argo's `label` tracking method. The key is configurable
// (`application.instanceLabelKey`); these are the stock and common overrides.
// Label values cap at 63 characters, truncating longer Application names.
const INSTANCE_LABELS: &[&str] = &["app.kubernetes.io/instance", "argocd.argoproj.io/instance"];

const CONDITION_PRIORITY: &[&str] = &[
    "ComparisonError",
    "InvalidSpecError",
    "SyncError",
    "UnknownError",
    "SharedResourceWarning",
    "OrphanedResourceWarning",
    "RepeatedResourceWarning",
];

pub(crate) const MAX_LISTED: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoSync {
    On { prune: bool, self_heal: bool },
    Suspended,
    Manual,
}

impl AutoSync {
    pub fn label(self) -> &'static str {
        match self {
            AutoSync::On { .. } => "on",
            AutoSync::Suspended => "suspended",
            AutoSync::Manual => "manual",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            AutoSync::On {
                prune: true,
                self_heal: true,
            } => "on (prune, selfHeal)",
            AutoSync::On {
                prune: true,
                self_heal: false,
            } => "on (prune)",
            AutoSync::On {
                prune: false,
                self_heal: true,
            } => "on (selfHeal)",
            other => other.label(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    Current,
    Context(String),
    Unresolved(String),
}

impl Destination {
    fn label(&self) -> String {
        match self {
            Destination::Current => "this cluster".into(),
            Destination::Context(c) => c.clone(),
            Destination::Unresolved(raw) if raw.is_empty() => "unknown".into(),
            Destination::Unresolved(raw) => raw.clone(),
        }
    }

    fn is_current(&self) -> bool {
        matches!(self, Destination::Current)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildAppState {
    pub sync: String,
    pub health: String,
    pub syncing: bool,
    pub suspended: bool,
}

impl ChildAppState {
    pub fn from_app(app: &DynamicObject) -> Self {
        Self {
            sync: sync_cell(app).to_string(),
            health: health_status(app).to_string(),
            syncing: operation_in_flight(app),
            suspended: auto_sync(app) == AutoSync::Suspended,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceRef {
    pub group: String,
    pub kind: String,
    pub namespace: String,
    pub name: String,
}

impl ResourceRef {
    pub fn label(&self) -> String {
        match (self.group.is_empty(), self.namespace.is_empty()) {
            (true, true) => format!("{}/{}", self.kind, self.name),
            (true, false) => format!("{}/{}/{}", self.kind, self.namespace, self.name),
            (false, true) => format!("{}.{}/{}", self.kind, self.group, self.name),
            (false, false) => format!(
                "{}.{}/{}/{}",
                self.kind, self.group, self.namespace, self.name
            ),
        }
    }

    // Serialized form Argo CD's `operation.sync.resources[]` expects.
    // Empty `group` (core API) and empty `namespace` (cluster-scoped) are
    // omitted, matching Argo CD's `SyncOperationResource` JSON.
    pub fn to_sync_json(&self) -> Value {
        let mut obj = serde_json::json!({
            "kind": self.kind,
            "name": self.name,
        });
        if !self.group.is_empty() {
            obj["group"] = serde_json::json!(self.group);
        }
        if !self.namespace.is_empty() {
            obj["namespace"] = serde_json::json!(self.namespace);
        }
        obj
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgocdSubjectKind {
    Application,
    ApplicationSet,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgocdSubject {
    pub kind: ArgocdSubjectKind,
    pub name: String,
    pub namespace: String,
}

#[derive(Debug, Clone)]
pub struct ManagedResource {
    pub kind: String,
    pub group: String,
    pub namespace: String,
    pub name: String,
    pub sync: String,
    pub health: String,
    pub requires_pruning: bool,
    pub plural: String,
    pub child_state: Option<ChildAppState>,
    pub syncing_in_parent: bool,
}

fn jump(dest: &Destination, plural: &str, namespace: &str, name: &str) -> Option<Target> {
    (dest.is_current() && !plural.is_empty()).then(|| Target {
        plural: plural.to_string(),
        namespace: (!namespace.is_empty()).then(|| namespace.to_string()),
        name: name.to_string(),
    })
}

impl ManagedResource {
    pub fn resource_ref(&self) -> ResourceRef {
        ResourceRef {
            group: self.group.clone(),
            kind: self.kind.clone(),
            namespace: self.namespace.clone(),
            name: self.name.clone(),
        }
    }

    fn target(&self, dest: &Destination) -> Option<Target> {
        jump(dest, &self.plural, &self.namespace, &self.name)
    }

    fn display_sync(&self) -> &str {
        if let Some(child) = &self.child_state {
            child.sync.as_str()
        } else if self.syncing_in_parent {
            "Syncing"
        } else {
            self.sync.as_str()
        }
    }

    fn display_health(&self) -> &str {
        self.child_state
            .as_ref()
            .map_or(self.health.as_str(), |c| c.health.as_str())
    }

    fn level(&self) -> Level {
        let sync = self.display_sync();
        let health = self.display_health();
        let parent_attention = self.child_state.is_some()
            && (self.syncing_in_parent || self.sync == "OutOfSync" || self.requires_pruning);
        match health {
            "Degraded" | "Missing" => Level::Critical,
            "Progressing" => Level::Warn,
            _ if sync == "OutOfSync" || sync == "Syncing" || parent_attention => Level::Warn,
            "Healthy" => Level::Good,
            _ => Level::Info,
        }
    }

    fn line(&self, qualified: bool) -> String {
        let mut s = if qualified && !self.group.is_empty() {
            format!("{}.{}/{}", self.kind, self.group, self.name)
        } else {
            format!("{}/{}", self.kind, self.name)
        };
        let state = match (self.display_sync(), self.display_health()) {
            ("", "") => String::new(),
            (sync, "") => sync.to_string(),
            ("", health) => health.to_string(),
            (sync, health) => format!("{sync} / {health}"),
        };
        if !state.is_empty() {
            s.push_str(&format!(": {state}"));
        }
        let mut tags: Vec<&str> = Vec::new();
        if let Some(child) = &self.child_state {
            if self.syncing_in_parent {
                tags.push("syncing in parent");
            } else if self.requires_pruning {
                tags.push("manifest requires pruning");
            } else if self.sync == "OutOfSync" {
                tags.push("manifest OutOfSync");
            }
            if child.suspended {
                tags.push("suspended");
            }
        }
        if !tags.is_empty() {
            s.push_str(&format!(" ({})", tags.join(", ")));
        }
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackingSource {
    Annotation,
    InstanceLabel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerRef {
    pub name: String,
    // The Application's own namespace, when the tracking id carries it. Argo
    // only writes it for Applications outside its default namespace, so
    // `None` means "wherever Argo CD lives".
    pub namespace: Option<String>,
    pub source: TrackingSource,
}

impl OwnerRef {
    pub fn is_annotation(&self) -> bool {
        self.source == TrackingSource::Annotation
    }
}

pub struct Evidence {
    pub subject: String,
    pub via: Option<String>,
    pub owner: Option<OwnerRef>,
    pub app: Option<DynamicObject>,
    pub destination: Destination,
    pub destination_namespace: String,
    pub resources: Vec<ManagedResource>,
    pub sync_results: Vec<SyncResult>,
}

fn str_at<'a>(d: &'a Value, p: &str) -> &'a str {
    d.pointer(p).and_then(Value::as_str).unwrap_or_default()
}

pub fn sync_status(app: &DynamicObject) -> &str {
    str_at(&app.data, "/status/sync/status")
}

pub fn health_status(app: &DynamicObject) -> &str {
    str_at(&app.data, "/status/health/status")
}

// `status.operationState.phase`: `Running`, `Terminating`, `Succeeded`,
// `Failed` or `Error`. It describes the last operation until the controller
// picks up the next one.
fn operation_phase(app: &DynamicObject) -> &str {
    str_at(&app.data, "/status/operationState/phase")
}

// A sync was requested (top-level `operation`, which the controller clears
// when it finishes) and the controller has not finished it.
pub fn operation_requested(app: &DynamicObject) -> bool {
    app.data.get("operation").is_some_and(|o| !o.is_null())
}

pub fn operation_in_flight(app: &DynamicObject) -> bool {
    operation_requested(app) || matches!(operation_phase(app), "Running" | "Terminating")
}

// The SYNC column. `status.sync.status` does not change while an Application
// that was already `Synced` syncs again, so an operation in flight reads
// `Syncing` instead.
pub fn sync_cell(app: &DynamicObject) -> &str {
    if operation_in_flight(app) {
        "Syncing"
    } else {
        sync_status(app)
    }
}

#[derive(Debug, Clone)]
pub struct SyncResult {
    pub kind: String,
    pub group: String,
    pub namespace: String,
    pub name: String,
    pub status: String,
    pub message: String,
    pub hook_type: String,
    pub hook_phase: String,
    pub plural: String,
}

impl SyncResult {
    fn failed(&self) -> bool {
        self.status == "SyncFailed" || matches!(self.hook_phase.as_str(), "Failed" | "Error")
    }

    fn hook_running(&self) -> bool {
        !self.hook_type.is_empty()
            && !self.failed()
            && matches!(self.hook_phase.as_str(), "Running" | "Terminating")
    }

    fn line(&self) -> String {
        // A hook can fail to apply (`SyncFailed`) while its phase says
        // nothing about that, so the status is shown whenever it failed.
        let state = match (self.hook_type.as_str(), self.hook_phase.as_str()) {
            ("", _) => self.status.clone(),
            (hook, "") => format!("{hook} hook {}", self.status),
            (hook, phase) if self.status == "SyncFailed" => {
                format!("{hook} hook {phase}, SyncFailed")
            }
            (hook, phase) => format!("{hook} hook {phase}"),
        };
        join(
            &format!("{}/{}: {state}", self.kind, self.name),
            &self.message,
        )
    }
}

pub fn sync_results(app: &DynamicObject) -> Vec<SyncResult> {
    let s = |v: &Value, k: &str| str_at(v, k).to_string();
    app.data
        .pointer("/status/operationState/syncResult/resources")
        .and_then(Value::as_array)
        .map(|rs| {
            rs.iter()
                .map(|r| SyncResult {
                    kind: s(r, "/kind"),
                    group: s(r, "/group"),
                    namespace: s(r, "/namespace"),
                    name: s(r, "/name"),
                    status: s(r, "/status"),
                    message: s(r, "/message"),
                    hook_type: s(r, "/hookType"),
                    hook_phase: s(r, "/hookPhase"),
                    plural: String::new(),
                })
                .collect()
        })
        .unwrap_or_default()
}

// The revision actually deployed. Argo writes it to `status.sync.revision`;
// mid-operation only the sync result carries it.
pub fn revision(app: &DynamicObject) -> &str {
    // A multi-source Application records one revision per source, in
    // `spec.sources` order, under the plural field and nothing under the
    // singular one. `revisions[0]` therefore matches the source shown.
    for path in [
        "/status/sync/revision",
        "/status/sync/revisions/0",
        "/status/operationState/syncResult/revision",
        "/status/operationState/syncResult/revisions/0",
    ] {
        let rev = str_at(&app.data, path);
        if !rev.is_empty() {
            return rev;
        }
    }
    ""
}

pub fn project(app: &DynamicObject) -> &str {
    str_at(&app.data, "/spec/project")
}

pub struct Source {
    pub repo_url: String,
    pub detail: String,
    pub revision: String,
}

// Every source, in `spec.sources` order.
//
// A multi-source Application pairs `spec.sources[i]` with
// `status.sync.revisions[i]`, so a chart and the repository holding its values
// each show where they came from instead of only the first one appearing.
pub fn sources(app: &DynamicObject) -> Vec<Source> {
    let d = &app.data;
    let url = |v: &Value| {
        v.get("repoURL")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let listed = d
        .pointer("/spec/sources")
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty());
    if let Some(list) = listed {
        // Mid-operation the revisions can exist only in the sync result, which
        // is the same fallback `revision` makes. Without it the first source
        // would show one and the rest none.
        let revisions = d
            .pointer("/status/sync/revisions")
            .or_else(|| d.pointer("/status/operationState/syncResult/revisions"))
            .and_then(Value::as_array);
        return list
            .iter()
            .enumerate()
            .map(|(i, source)| Source {
                repo_url: url(source),
                detail: source_detail(source),
                revision: revisions
                    .and_then(|r| r.get(i))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
            .collect();
    }
    match d.pointer("/spec/source") {
        Some(source) => vec![Source {
            repo_url: url(source),
            detail: source_detail(source),
            revision: revision(app).to_string(),
        }],
        None => Vec::new(),
    }
}

pub fn auto_sync(app: &DynamicObject) -> AutoSync {
    if let Some(automated) = app.data.pointer("/spec/syncPolicy/automated")
        && !automated.is_null()
    {
        let flag = |k: &str| automated.get(k).and_then(Value::as_bool).unwrap_or(false);
        return AutoSync::On {
            prune: flag("prune"),
            self_heal: flag("selfHeal"),
        };
    }
    let stashed = app
        .metadata
        .annotations
        .as_ref()
        .is_some_and(|a| a.contains_key(AUTOMATED_STASH));
    if stashed {
        AutoSync::Suspended
    } else {
        AutoSync::Manual
    }
}

pub fn operation_sync_resources(app: &DynamicObject) -> Vec<ResourceRef> {
    if !operation_in_flight(app) {
        return Vec::new();
    }
    // When `operation` is set, it is authoritative for the active/pending sync;
    // do not fall back to a finished selective sync still sitting in
    // `status.operationState`.
    let list = if app.data.pointer("/operation").is_some_and(|v| !v.is_null()) {
        app.data.pointer("/operation/sync/resources")
    } else {
        app.data
            .pointer("/status/operationState/operation/sync/resources")
    }
    .and_then(Value::as_array);
    let Some(rs) = list else {
        return Vec::new();
    };
    let s = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    rs.iter()
        .filter_map(|r| {
            let kind = s(r, "kind");
            let name = s(r, "name");
            (!kind.is_empty() && !name.is_empty()).then(|| ResourceRef {
                group: s(r, "group"),
                kind,
                namespace: s(r, "namespace"),
                name,
            })
        })
        .collect()
}

pub fn managed_resources(app: &DynamicObject) -> Vec<ManagedResource> {
    let syncing_refs = operation_sync_resources(app);
    let syncing: HashSet<(&str, &str, &str, &str)> = syncing_refs
        .iter()
        .map(|r| {
            (
                r.group.as_str(),
                r.kind.as_str(),
                r.namespace.as_str(),
                r.name.as_str(),
            )
        })
        .collect();
    let s = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    app.data
        .pointer("/status/resources")
        .and_then(Value::as_array)
        .map(|rs| {
            rs.iter()
                .map(|r| {
                    let kind = s(r, "kind");
                    let group = s(r, "group");
                    let namespace = s(r, "namespace");
                    let name = s(r, "name");
                    let syncing_in_parent = !syncing.is_empty()
                        && syncing.contains(&(
                            group.as_str(),
                            kind.as_str(),
                            namespace.as_str(),
                            name.as_str(),
                        ));
                    ManagedResource {
                        kind,
                        group,
                        namespace,
                        name,
                        sync: s(r, "status"),
                        health: r
                            .pointer("/health/status")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        requires_pruning: r
                            .get("requiresPruning")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        plural: String::new(),
                        child_state: None,
                        syncing_in_parent,
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

// `status.conditions[]` on an ApplicationSet: `ErrorOccurred` wins over
// `ResourcesUpToDate` when both are stale, and the words match ones the
// rest of the app already colors (`Error` red, `Synced` green) rather than
// invent a status vocabulary of one.
//
// `ResourcesUpToDate` is the condition *type*; the controller reuses the
// name `ApplicationSetUpToDate` as its *reason*, which reads like a type at
// a glance but never appears in `type` itself.
pub fn applicationset_status(appset: &DynamicObject) -> &'static str {
    let is_true = |t: &str| {
        appset
            .data
            .pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|cs| {
                cs.iter().any(|c| {
                    c.get("type").and_then(Value::as_str) == Some(t)
                        && c.get("status").and_then(Value::as_str) == Some("True")
                })
            })
    };
    if is_true("ErrorOccurred") {
        "Error"
    } else if is_true("ResourcesUpToDate") {
        "Synced"
    } else {
        "Unknown"
    }
}

fn applicationset_error(appset: &DynamicObject) -> Option<&str> {
    appset
        .data
        .pointer("/status/conditions")
        .and_then(Value::as_array)?
        .iter()
        .find(|c| {
            c.get("type").and_then(Value::as_str) == Some("ErrorOccurred")
                && c.get("status").and_then(Value::as_str) == Some("True")
        })?
        .get("message")
        .and_then(Value::as_str)
}

pub fn generators(appset: &DynamicObject) -> Vec<String> {
    appset
        .data
        .pointer("/spec/generators")
        .and_then(Value::as_array)
        .map(|gens| gens.iter().flat_map(generator_names).collect())
        .unwrap_or_default()
}

fn generator_names(generator: &Value) -> Vec<String> {
    let Some(obj) = generator.as_object() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for (key, val) in obj {
        if key == "selector" {
            continue;
        }
        if matches!(key.as_str(), "matrix" | "merge")
            && let Some(nested) = val.get("generators").and_then(Value::as_array)
        {
            names.extend(nested.iter().flat_map(generator_names));
        } else {
            names.push(key.clone());
        }
    }
    names
}

pub fn describe_applicationset(
    appset: &DynamicObject,
    subject: &str,
    resources: &[ManagedResource],
) -> Vec<Finding> {
    let mut out = Vec::new();

    let status = applicationset_status(appset);
    let level = match status {
        "Error" => Level::Critical,
        "Synced" => Level::Good,
        _ => Level::Info,
    };
    out.push(finding(0, level, format!("{subject}: {status}")));
    if let Some(msg) = applicationset_error(appset) {
        out.push(finding(1, Level::Critical, msg.to_string()));
    }

    out.push(finding(0, Level::Heading, "Generators"));
    let gens = generators(appset);
    if gens.is_empty() {
        out.push(finding(1, Level::Info, "none configured"));
    } else {
        out.push(finding(1, Level::Info, gens.join(", ")));
    }

    out.push(finding(
        0,
        Level::Heading,
        format!("Applications ({})", resources.len()),
    ));
    if resources.is_empty() {
        out.push(finding(1, Level::Info, "none generated"));
    }
    let mut seen: HashMap<(&str, &str, &str), usize> = HashMap::new();
    for r in resources {
        *seen
            .entry((r.kind.as_str(), r.namespace.as_str(), r.name.as_str()))
            .or_default() += 1;
    }
    for r in resources.iter().take(MAX_LISTED) {
        let qualified = seen
            .get(&(r.kind.as_str(), r.namespace.as_str(), r.name.as_str()))
            .is_some_and(|n| *n > 1);
        let mut f = finding(1, r.level(), r.line(qualified));
        // The Applications an ApplicationSet produces are always objects in
        // the same cluster the ApplicationSet itself was just read from.
        if let Some(t) = r.target(&Destination::Current) {
            f = f.with_target(t);
        }
        out.push(f);
    }
    if resources.len() > MAX_LISTED {
        out.push(finding(
            1,
            Level::Info,
            format!("… and {} more", resources.len() - MAX_LISTED),
        ));
    }

    out
}

pub fn destination_ref(app: &DynamicObject) -> (&str, &str) {
    (
        str_at(&app.data, "/spec/destination/server"),
        str_at(&app.data, "/spec/destination/name"),
    )
}

// The kubeconfig context serving a `spec.destination.name`, from
// `(context name, cluster entry name)` pairs in kubeconfig order.
//
// Argo registers a cluster under a free-form name, and a kubeconfig rarely
// spells the context the same way. Three tiers, first hit wins: a context
// named exactly `name`; a context whose cluster entry is named `name`; a
// context whose cluster entry ends in `/name` — the EKS shape, where
// `aws eks update-kubeconfig` names the entry by ARN
// (`arn:aws:eks:…:cluster/eks-dev-general`) while Argo holds the bare
// cluster name. Within a tier the first context in file order wins, so a
// short alias and the full name pointing at one cluster both resolve.
//
// Two guards. The ARN tail is only trusted when exactly one cluster entry
// carries it — the same bare name in two accounts or regions is ambiguous,
// and guessing would send `:ctx` to the wrong cluster. And Argo's reserved
// `in-cluster` is matched by an exact context name only: a cluster entry
// that happens to be called that must not turn the local Application remote.
pub fn context_for_name(name: &str, contexts: &[(String, String)]) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let first = |pred: &dyn Fn(&str, &str) -> bool| {
        contexts
            .iter()
            .find(|(ctx, cluster)| pred(ctx, cluster))
            .map(|(ctx, _)| ctx.clone())
    };
    let exact = first(&|ctx, _| ctx == name);
    if exact.is_some() || name == "in-cluster" {
        return exact;
    }
    first(&|_, cluster| cluster == name).or_else(|| {
        let mut tails = contexts
            .iter()
            .filter(|(_, cluster)| cluster.rsplit('/').next() == Some(name))
            .map(|(_, cluster)| cluster.as_str());
        let only = tails.next()?;
        if tails.any(|c| c != only) {
            return None;
        }
        first(&|_, cluster| cluster == only)
    })
}

pub fn destination_namespace(app: &DynamicObject) -> &str {
    str_at(&app.data, "/spec/destination/namespace")
}

// The Application managing `obj`, from Argo's tracking metadata. The
// annotation is preferred: exact, and not subject to the label length cap.
pub fn owner_ref(obj: &DynamicObject) -> Option<OwnerRef> {
    let annotated = obj
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(TRACKING_ANNOTATION))
        // The annotation is `<app>:<group>/<kind>:<namespace>/<name>`; only the
        // first field names the Application.
        .and_then(|id| id.split(':').next())
        .filter(|v| !v.is_empty());
    if let Some(instance) = annotated {
        return Some(parse_instance(instance, TrackingSource::Annotation));
    }
    let labels = obj.metadata.labels.as_ref()?;
    let instance = INSTANCE_LABELS
        .iter()
        .find_map(|k| labels.get(*k))
        .filter(|v| !v.is_empty())?;
    Some(parse_instance(instance, TrackingSource::InstanceLabel))
}

// Whether `obj` names `uid` among its `ownerReferences`.
//
// `status.resources[]` is flat: it holds what the Application applies, not what
// those objects went on to create. The parent/child edges exist only on the
// children themselves.
pub fn owned_by(obj: &DynamicObject, uid: &str) -> bool {
    !uid.is_empty()
        && obj
            .metadata
            .owner_references
            .as_ref()
            .is_some_and(|refs| refs.iter().any(|r| r.uid == uid))
}

pub fn descendant_state(obj: &DynamicObject) -> Cow<'_, str> {
    // A pod stuck pulling or crash-looping reports `Running`-adjacent phases
    // that hide the reason, so the waiting reason wins when there is one.
    if let Some(reason) = waiting_reason(obj) {
        return Cow::Borrowed(reason);
    }
    let phase = str_at(&obj.data, "/status/phase");
    if !phase.is_empty() {
        return Cow::Borrowed(phase);
    }
    if let Some(state) = job_state(obj) {
        return Cow::Borrowed(state);
    }
    // Desired comes from the spec: `status.replicas` is what exists right now,
    // so a scaling ReplicaSet would otherwise read as fully ready.
    let desired = obj
        .data
        .pointer("/spec/replicas")
        .or_else(|| obj.data.pointer("/status/replicas"))
        .and_then(Value::as_i64);
    let ready = obj
        .data
        .pointer("/status/readyReplicas")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    match desired {
        Some(0) | None => Cow::Borrowed(""),
        Some(n) => Cow::Owned(format!("{ready}/{n} ready")),
    }
}

// Whether `spec.replicas` is explicitly zero. An absent value defaults to one,
// and list responses omit per-item kinds, so the caller supplies the kind.
pub fn scaled_to_zero(obj: &DynamicObject) -> bool {
    obj.data.pointer("/spec/replicas").and_then(Value::as_i64) == Some(0)
}

fn waiting_reason(obj: &DynamicObject) -> Option<&str> {
    obj.data
        .pointer("/status/containerStatuses")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|c| c.pointer("/state/waiting/reason").and_then(Value::as_str))
        .filter(|r| !r.is_empty())
}

// `Complete` or `Failed` from a Job's conditions.
//
// Searched by type rather than by position: the job controller holds the
// terminal condition back until every pod is gone and marks the outcome with
// `SuccessCriteriaMet` or `FailureTarget` meanwhile, so on any supported
// Kubernetes the first true condition is not the one that says how it ended.
//
// `FailureTarget` and `SuccessCriteriaMet` are surfaced too, mapped the same
// way `col_job_status` maps them for the Jobs table: a Job can sit in that
// delay for a while, and the search must see a failure the moment the
// controller commits to it rather than wait for pod cleanup to finish.
fn job_state(obj: &DynamicObject) -> Option<&str> {
    let conditions = obj
        .data
        .pointer("/status/conditions")
        .and_then(Value::as_array)?;
    let is_true = |kind: &str| {
        conditions.iter().any(|c| {
            c.get("type").and_then(Value::as_str) == Some(kind)
                && c.get("status").and_then(Value::as_str) == Some("True")
        })
    };
    if is_true("Failed") || is_true("FailureTarget") {
        Some("Failed")
    } else if is_true("Complete") {
        Some("Complete")
    } else if is_true("SuccessCriteriaMet") {
        Some("Completing")
    } else {
        None
    }
}

// Whether `app` lists this object in `status.resources[]`.
//
// Two Argo CD instances in one cluster can hold same-named Applications, and
// the tracking metadata rarely says which namespace to look in.
pub fn manages(app: &DynamicObject, kind: &str, group: &str, namespace: &str, name: &str) -> bool {
    app.data
        .pointer("/status/resources")
        .and_then(Value::as_array)
        .is_some_and(|rs| {
            rs.iter().any(|r| {
                let f = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default();
                f("kind") == kind
                    && f("group") == group
                    && f("name") == name
                    && f("namespace") == namespace
            })
        })
}

// Split Argo's instance name into namespace and name.
//
// Argo writes `<namespace>_<name>` for an Application outside its own
// namespace, a bare `<name>` otherwise. Kubernetes forbids underscores in both
// names and namespaces, so the first one is unambiguously the separator.
fn parse_instance(instance: &str, source: TrackingSource) -> OwnerRef {
    match instance.split_once('_') {
        Some((ns, name)) if !ns.is_empty() && !name.is_empty() => OwnerRef {
            name: name.to_string(),
            namespace: Some(ns.to_string()),
            source,
        },
        _ => OwnerRef {
            name: instance.to_string(),
            namespace: None,
            source,
        },
    }
}

fn primary_condition(app: &DynamicObject) -> Option<(String, String)> {
    let conds = app
        .data
        .pointer("/status/conditions")
        .and_then(Value::as_array)?;
    let read = |c: &Value| {
        (
            c.get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            c.get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        )
    };
    for want in CONDITION_PRIORITY {
        if let Some(c) = conds
            .iter()
            .find(|c| c.get("type").and_then(Value::as_str) == Some(want))
        {
            return Some(read(c));
        }
    }
    // Deliberately no fallback: Argo also records informational conditions, and
    // surfacing one as a blocker would hide "synced and healthy".
    None
}

pub fn describe(ev: &Evidence, now: i64) -> Vec<Finding> {
    let mut out = Vec::new();

    let Some(app) = &ev.app else {
        return match (&ev.via, &ev.owner) {
            (Some(via), None) => vec![
                finding(0, Level::Info, format!("{via} is not managed by Argo CD")),
                finding(
                    1,
                    Level::Info,
                    "no tracking-id annotation or instance label found",
                ),
            ],
            (Some(via), Some(owner)) if owner.is_annotation() => vec![
                finding(
                    0,
                    Level::Warn,
                    format!("{via} is tracked by {}, which was not found", owner.name),
                ),
                finding(
                    1,
                    Level::Info,
                    match &owner.namespace {
                        Some(ns) => format!("looked in namespace {ns}"),
                        None => "looked in every namespace".into(),
                    },
                ),
            ],
            (Some(via), Some(owner)) => vec![
                finding(0, Level::Info, format!("{via} is not managed by Argo CD")),
                finding(
                    1,
                    Level::Info,
                    format!(
                        "an instance label names {}, but no Application by that name claims this object (Helm sets that label too)",
                        owner.name
                    ),
                ),
            ],
            _ => vec![finding(0, Level::Warn, format!("{} not found", ev.subject))],
        };
    };

    let sync = sync_status(app);
    let display_sync = sync_cell(app);
    let health = health_status(app);

    out.push(finding(
        0,
        headline_level(display_sync, health),
        headline(ev, app, display_sync, health, now),
    ));

    out.push(finding(0, Level::Heading, "Application"));
    let project = project(app);
    if !project.is_empty() {
        out.push(finding(1, Level::Info, format!("project {project}")));
    }
    let dest = ev.destination.label();
    let dest_line = if ev.destination_namespace.is_empty() {
        format!("destination {dest}")
    } else {
        format!("destination {dest}/{}", ev.destination_namespace)
    };
    out.push(finding(1, Level::Info, dest_line));
    let auto = auto_sync(app);
    let auto_level = match auto {
        AutoSync::Suspended => Level::Warn,
        _ => Level::Info,
    };
    out.push(finding(
        1,
        auto_level,
        format!("auto-sync: {}", auto.detail()),
    ));
    let sources = sources(app);
    let per_source_revisions = sources.len() > 1 && sources.iter().any(|s| !s.revision.is_empty());
    let rev = revision(app);
    if !per_source_revisions && !rev.is_empty() {
        out.push(finding(
            1,
            Level::Info,
            format!("revision {}", short_revision(rev)),
        ));
    }

    out.extend(operation_findings(ev, app, now));

    out.push(finding(0, Level::Heading, "Source"));
    if sources.is_empty() {
        out.push(finding(1, Level::Info, "no source in spec"));
    }
    for source in &sources {
        out.push(finding(1, Level::Info, short(&source.repo_url)));
        let mut detail = source.detail.clone();
        if sources.len() > 1 && !source.revision.is_empty() {
            if !detail.is_empty() {
                detail.push_str(" · ");
            }
            detail.push_str(&format!("revision {}", short_revision(&source.revision)));
        }
        if !detail.is_empty() {
            out.push(finding(2, Level::Info, detail));
        }
    }

    out.push(finding(
        0,
        Level::Heading,
        format!("Managed resources ({})", ev.resources.len()),
    ));
    if ev.resources.is_empty() {
        out.push(finding(1, Level::Info, "none reported"));
    }
    let mut seen: HashMap<(&str, &str, &str), usize> = HashMap::new();
    for r in &ev.resources {
        *seen
            .entry((r.kind.as_str(), r.namespace.as_str(), r.name.as_str()))
            .or_default() += 1;
    }
    for r in ev.resources.iter().take(MAX_LISTED) {
        let qualified = seen
            .get(&(r.kind.as_str(), r.namespace.as_str(), r.name.as_str()))
            .is_some_and(|n| *n > 1);
        let mut f = finding(1, r.level(), r.line(qualified));
        if let Some(t) = r.target(&ev.destination) {
            f = f.with_target(t);
        }
        out.push(f);
    }
    if ev.resources.len() > MAX_LISTED {
        out.push(finding(
            1,
            Level::Info,
            format!("… and {} more", ev.resources.len() - MAX_LISTED),
        ));
    }

    out.push(finding(0, Level::Heading, "Blocking"));
    for (level, text) in sync_summary(ev, app, sync, health) {
        out.push(finding(1, level, text));
    }

    out
}

fn headline(ev: &Evidence, app: &DynamicObject, sync: &str, health: &str, now: i64) -> String {
    let subject = match &ev.via {
        Some(via) => format!("{via} is managed by {}", ev.subject),
        None => ev.subject.clone(),
    };
    let base = match (sync, health) {
        ("", "") => format!("{subject}: no status yet"),
        (s, "") => format!("{subject}: {s}"),
        ("", h) => format!("{subject}: {h}"),
        (s, h) => format!("{subject}: {s} / {h}"),
    };
    match health_since(app, now) {
        Some(since) if !health.is_empty() => format!("{base} (since {since})"),
        _ => base,
    }
}

// How long an Application has held its current health, from
// `status.health.lastTransitionTime`. `None` when Argo hasn't written the
// field (older versions may not), it doesn't parse, or it is somehow ahead
// of `now` (clock skew, not a real case worth reporting as negative).
pub fn health_since(app: &DynamicObject, now: i64) -> Option<String> {
    ago(app, "/status/health/lastTransitionTime", now)
}

const MAX_SYNC_RESULTS: usize = 10;

fn operation_findings(ev: &Evidence, app: &DynamicObject, now: i64) -> Vec<Finding> {
    let requested = operation_requested(app);
    let phase = operation_phase(app);
    if !requested && phase.is_empty() {
        return Vec::new();
    }
    let mut out = vec![finding(0, Level::Heading, "Sync operation")];
    let running = matches!(phase, "Running" | "Terminating");
    // The state on the Application still describes the previous operation
    // until the controller picks the new one up.
    if requested && !running {
        out.push(finding(
            1,
            Level::Info,
            "requested, waiting for the Argo CD controller",
        ));
        return out;
    }

    let level = match phase {
        "Succeeded" => Level::Good,
        "Failed" | "Error" => Level::Critical,
        _ => Level::Info,
    };
    let (field, verb) = if running {
        ("/status/operationState/startedAt", "started")
    } else {
        ("/status/operationState/finishedAt", "finished")
    };
    let line = match ago(app, field, now) {
        Some(ago) => format!("{phase}, {verb} {ago} ago"),
        None => phase.to_string(),
    };
    out.push(finding(1, level, line));
    let message = str_at(&app.data, "/status/operationState/message");
    if !message.is_empty() {
        out.push(finding(2, level, crate::text::one_line(message)));
    }

    let results = &ev.sync_results;
    let count = |f: &dyn Fn(&SyncResult) -> bool| results.iter().filter(|r| f(r)).count();
    let mut parts: Vec<String> = [
        (
            count(&|r| r.hook_type.is_empty() && r.status == "Synced"),
            "synced",
        ),
        (count(&|r| r.status == "Pruned"), "pruned"),
        (count(&|r| r.status == "PruneSkipped"), "prune skipped"),
        (count(&SyncResult::failed), "failed"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, label)| format!("{n} {label}"))
    .collect();
    match count(&SyncResult::hook_running) {
        0 => {}
        1 => parts.push("1 hook running".into()),
        n => parts.push(format!("{n} hooks running")),
    }
    if !parts.is_empty() {
        out.push(finding(1, Level::Info, parts.join(" · ")));
    }

    let listed: Vec<(&SyncResult, Level)> = results
        .iter()
        .filter(|r| r.failed())
        .map(|r| (r, Level::Critical))
        .chain(
            results
                .iter()
                .filter(|r| r.hook_running())
                .map(|r| (r, Level::Warn)),
        )
        .collect();
    for (r, level) in listed.iter().take(MAX_SYNC_RESULTS) {
        let mut f = finding(1, *level, r.line());
        if let Some(t) = jump(&ev.destination, &r.plural, &r.namespace, &r.name) {
            f = f.with_target(t);
        }
        out.push(f);
    }
    if listed.len() > MAX_SYNC_RESULTS {
        out.push(finding(
            1,
            Level::Info,
            format!("… and {} more", listed.len() - MAX_SYNC_RESULTS),
        ));
    }
    out
}

fn ago(app: &DynamicObject, pointer: &str, now: i64) -> Option<String> {
    let secs = str_at(&app.data, pointer)
        .parse::<Timestamp>()
        .ok()?
        .as_second();
    (now >= secs).then(|| humanize(now - secs))
}

fn headline_level(sync: &str, health: &str) -> Level {
    match health {
        "Degraded" | "Missing" | "Unknown" => Level::Critical,
        "Progressing" => Level::Info,
        "Healthy" if sync == "Synced" => Level::Good,
        _ => Level::Warn,
    }
}

fn source_detail(source: &Value) -> String {
    let mut parts = Vec::new();
    for (label, field) in [
        ("path", "path"),
        ("chart", "chart"),
        ("ref", "ref"),
        ("targetRevision", "targetRevision"),
    ] {
        let value = source
            .get(field)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty());
        if let Some(value) = value {
            parts.push(format!("{label} {value}"));
        }
    }
    parts.join(" · ")
}

// Whether the Application is unhealthy and nothing in its own status says why.
//
// True is the case worth searching the cluster for: with
// `controller.resource.health.persist` off, which is the Argo CD default,
// `status.resources[].health` is never written and the health rolled up to the
// Application is all there is.
pub fn health_unexplained(app: &DynamicObject, resources: &[ManagedResource]) -> bool {
    matches!(health_status(app), "Degraded" | "Missing") && health_causes(app, resources).is_empty()
}

fn health_causes(app: &DynamicObject, resources: &[ManagedResource]) -> Vec<(Level, String)> {
    let mut out = Vec::new();

    let phase = str_at(&app.data, "/status/operationState/phase");
    if matches!(phase, "Failed" | "Error") {
        let msg = str_at(&app.data, "/status/operationState/message");
        out.push((Level::Critical, join(&format!("last sync {phase}"), msg)));
    }

    if let Some((kind, message)) = primary_condition(app) {
        let level = match kind.as_str() {
            "ComparisonError" | "InvalidSpecError" | "SyncError" | "UnknownError" => {
                Level::Critical
            }
            _ => Level::Warn,
        };
        out.push((level, join(&kind, &message)));
    }

    let broken: Vec<&ManagedResource> = resources
        .iter()
        .filter(|r| matches!(r.health.as_str(), "Degraded" | "Missing"))
        .collect();
    for r in broken.iter().take(5) {
        out.push((
            Level::Critical,
            format!("{}/{} is {}", r.kind, r.name, r.health),
        ));
    }
    if broken.len() > 5 {
        out.push((
            Level::Critical,
            format!("… and {} more unhealthy", broken.len() - 5),
        ));
    }

    out
}

fn policy_causes(app: &DynamicObject) -> Vec<(Level, String)> {
    if auto_sync(app) == AutoSync::Suspended {
        return vec![(
            Level::Warn,
            "auto-sync suspended, so this Application will not sync itself".into(),
        )];
    }
    Vec::new()
}

// Managed resources the cluster no longer matches, each with the way it
// differs. The field-level diff is computed by Argo CD's controller and never
// written to the Application, so a resource that exists on both sides can only
// be pointed at `argocd app diff`. Per-resource health is only there when
// `controller.resource.health.persist` is on, so without it a resource that
// was never created can't be told apart from one that differs.
fn drift_causes(app: &DynamicObject, resources: &[ManagedResource]) -> Vec<(Level, String)> {
    let mut out = Vec::new();
    let drifted: Vec<&ManagedResource> =
        resources.iter().filter(|r| r.sync == "OutOfSync").collect();
    for r in drifted.iter().take(5) {
        let why = if r.requires_pruning {
            "in the cluster but no longer in git (requires pruning)"
        } else {
            match r.health.as_str() {
                "Missing" => "in git but not created in the cluster",
                "" => "missing from the cluster or differs from git",
                _ => "live object differs from git",
            }
        };
        out.push((
            Level::Warn,
            format!("{}/{} is OutOfSync: {why}", r.kind, r.name),
        ));
    }
    if drifted.len() > 5 {
        out.push((
            Level::Warn,
            format!("… and {} more OutOfSync", drifted.len() - 5),
        ));
    }
    let differs = drifted
        .iter()
        .any(|r| !r.requires_pruning && r.health != "Missing");
    if differs {
        let name = app.metadata.name.as_deref().unwrap_or_default();
        out.push((
            Level::Info,
            format!("field-level diff: argocd app diff {name}"),
        ));
    }
    out
}

fn sync_summary(
    ev: &Evidence,
    app: &DynamicObject,
    sync: &str,
    health: &str,
) -> Vec<(Level, String)> {
    let mut out = policy_causes(app);
    let health_causes = health_causes(app, &ev.resources);
    let unexplained = health_causes.is_empty();
    out.extend(health_causes);

    // Argo can roll a health up from live cluster state it does not publish per
    // resource, leaving nothing above to name. Decided from the health causes
    // alone: neither drift nor a suspended policy answers why something broke.
    if unexplained && matches!(health, "Degraded" | "Missing" | "Progressing") {
        let level = if health == "Progressing" {
            Level::Warn
        } else {
            Level::Critical
        };
        let message = str_at(&app.data, "/status/health/message");
        out.push((
            level,
            join(
                &format!("{health}, but no managed resource reports it"),
                message,
            ),
        ));
    }

    out.extend(drift_causes(app, &ev.resources));

    if out.is_empty() {
        let rev = revision(app);
        let at = if rev.is_empty() {
            String::new()
        } else {
            format!(" at {}", short_revision(rev))
        };
        let line = match (sync, health) {
            ("Synced", "Healthy") => format!("synced and healthy{at}"),
            ("", "") => "no status reported yet".to_string(),
            (s, h) => format!("{s} / {h}{at}"),
        };
        let level = if sync == "Synced" && health == "Healthy" {
            Level::Good
        } else {
            Level::Info
        };
        out.push((level, line));
    }

    out
}

fn finding(indent: u8, level: Level, text: impl Into<String>) -> Finding {
    Finding {
        indent,
        level,
        text: text.into(),
        target: None,
    }
}

fn join(label: &str, message: &str) -> String {
    if message.is_empty() {
        label.to_string()
    } else {
        format!("{label} — {}", crate::text::one_line(message))
    }
}

fn short(s: &str) -> String {
    crate::text::ellipsize(s.trim(), 80)
}

fn short_revision(rev: &str) -> String {
    let rev = rev.trim();
    if rev.len() >= 40 && rev.chars().all(|c| c.is_ascii_hexdigit()) {
        rev[..7].to_string()
    } else {
        short(rev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columns::now_secs;
    use serde_json::json;

    #[test]
    fn messages_are_never_cut() {
        let msg = format!(
            "one or more objects failed to apply:\n{}last",
            "x".repeat(200)
        );
        let joined = join("SyncFailed", &msg);
        assert!(joined.ends_with("last"), "{joined}");
        assert!(!joined.contains('\n'));
    }

    fn app(value: serde_json::Value) -> DynamicObject {
        serde_json::from_value(value).expect("valid Application")
    }

    fn healthy() -> DynamicObject {
        app(json!({
            "apiVersion": "argoproj.io/v1alpha1",
            "kind": "Application",
            "metadata": {"name": "guestbook", "namespace": "argocd"},
            "spec": {
                "project": "default",
                "source": {
                    "repoURL": "https://github.com/argoproj/argocd-example-apps",
                    "path": "guestbook",
                    "targetRevision": "HEAD"
                },
                "destination": {"server": "https://kubernetes.default.svc", "namespace": "guestbook"},
                "syncPolicy": {"automated": {"prune": true, "selfHeal": true}}
            },
            "status": {
                "sync": {"status": "Synced", "revision": "53e28ff20cc530b9ada2173fbbd64d48338583ba"},
                "health": {"status": "Healthy"},
                "resources": [
                    {"version": "v1", "kind": "Service", "namespace": "guestbook", "name": "guestbook-ui",
                     "status": "Synced", "health": {"status": "Healthy"}}
                ]
            }
        }))
    }

    fn evidence(obj: DynamicObject, destination: Destination) -> Evidence {
        let mut resources = managed_resources(&obj);
        for r in &mut resources {
            r.plural = format!("{}s", r.kind.to_lowercase());
        }
        let mut sync_results = sync_results(&obj);
        for r in &mut sync_results {
            r.plural = format!("{}s", r.kind.to_lowercase());
        }
        Evidence {
            subject: "Application/guestbook".into(),
            via: None,
            owner: None,
            destination_namespace: destination_namespace(&obj).to_string(),
            app: Some(obj),
            destination,
            resources,
            sync_results,
        }
    }

    fn texts(findings: &[Finding]) -> Vec<String> {
        findings.iter().map(|f| f.text.clone()).collect()
    }

    #[test]
    fn degraded_health_with_a_silent_resource_list_is_unexplained() {
        let mut obj = healthy();
        obj.data["status"]["health"]["status"] = json!("Degraded");
        obj.data["status"]["resources"] = json!([
            {"version": "v1", "kind": "Service", "namespace": "guestbook",
             "name": "guestbook-ui", "status": "Synced"}
        ]);
        let resources = managed_resources(&obj);
        assert!(health_unexplained(&obj, &resources));
    }

    #[test]
    fn a_degraded_resource_or_a_condition_explains_the_health() {
        let mut broken = healthy();
        broken.data["status"]["health"]["status"] = json!("Degraded");
        broken.data["status"]["resources"] = json!([
            {"version": "v1", "kind": "Service", "namespace": "guestbook",
             "name": "guestbook-ui", "status": "Synced", "health": {"status": "Degraded"}}
        ]);
        assert!(!health_unexplained(&broken, &managed_resources(&broken)));

        let mut reported = healthy();
        reported.data["status"]["health"]["status"] = json!("Degraded");
        reported.data["status"]["conditions"] =
            json!([{"type": "SyncError", "message": "repo not found"}]);
        assert!(!health_unexplained(
            &reported,
            &managed_resources(&reported)
        ));
    }

    #[test]
    fn a_healthy_application_is_never_unexplained() {
        let obj = healthy();
        assert!(!health_unexplained(&obj, &managed_resources(&obj)));
    }

    #[test]
    fn healthy_application_reports_synced_and_healthy() {
        let ev = evidence(healthy(), Destination::Current);
        let out = describe(&ev, now_secs());
        assert_eq!(out[0].text, "Application/guestbook: Synced / Healthy");
        assert_eq!(out[0].level, Level::Good);
        assert!(
            texts(&out)
                .iter()
                .any(|t| t == "synced and healthy at 53e28ff")
        );
    }

    #[test]
    fn automated_block_reads_as_on_with_its_flags() {
        assert_eq!(
            auto_sync(&healthy()),
            AutoSync::On {
                prune: true,
                self_heal: true
            }
        );
        let on = AutoSync::On {
            prune: true,
            self_heal: true,
        };
        assert_eq!(on.label(), "on");
        assert_eq!(on.detail(), "on (prune, selfHeal)");
    }

    #[test]
    fn missing_automated_is_manual_unless_sofka_stashed_it() {
        let mut obj = healthy();
        obj.data["spec"]["syncPolicy"] = json!({});
        assert_eq!(auto_sync(&obj), AutoSync::Manual);

        obj.metadata.annotations = Some(
            [(AUTOMATED_STASH.to_string(), "e30=".to_string())]
                .into_iter()
                .collect(),
        );
        assert_eq!(auto_sync(&obj), AutoSync::Suspended);
    }

    #[test]
    fn suspended_auto_sync_is_called_out_as_blocking() {
        let mut obj = healthy();
        obj.data["spec"]["syncPolicy"] = json!({});
        obj.metadata.annotations = Some(
            [(AUTOMATED_STASH.to_string(), "e30=".to_string())]
                .into_iter()
                .collect(),
        );
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        assert!(
            texts(&out)
                .iter()
                .any(|t| t.starts_with("auto-sync suspended"))
        );
    }

    #[test]
    fn degraded_resource_is_named_in_the_summary() {
        let mut obj = healthy();
        obj.data["status"]["health"]["status"] = json!("Degraded");
        obj.data["status"]["resources"][0]["health"]["status"] = json!("Degraded");
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        assert_eq!(out[0].level, Level::Critical);
        assert!(
            texts(&out)
                .iter()
                .any(|t| t == "Service/guestbook-ui is Degraded")
        );
    }

    #[test]
    fn a_degraded_application_no_resource_explains_says_so() {
        let mut obj = healthy();
        obj.data["status"]["health"]["status"] = json!("Degraded");
        obj.data["status"]["resources"][0]["health"] = json!(null);
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        assert!(
            texts(&out)
                .iter()
                .any(|t| t == "Degraded, but no managed resource reports it"),
            "{:?}",
            texts(&out)
        );
    }

    #[test]
    fn out_of_sync_resource_is_named_in_the_summary() {
        let mut obj = healthy();
        obj.data["status"]["sync"]["status"] = json!("OutOfSync");
        obj.data["status"]["resources"][0]["status"] = json!("OutOfSync");
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        assert!(
            texts(&out)
                .iter()
                .any(|t| t == "Service/guestbook-ui is OutOfSync: live object differs from git")
        );
        assert!(
            texts(&out)
                .iter()
                .any(|t| t == "field-level diff: argocd app diff guestbook")
        );
    }

    #[test]
    fn out_of_sync_resources_say_how_they_drifted() {
        let mut obj = healthy();
        obj.data["status"]["sync"]["status"] = json!("OutOfSync");
        obj.data["status"]["resources"] = json!([
            {"version": "v1", "kind": "ConfigMap", "namespace": "guestbook",
             "name": "old", "status": "OutOfSync", "requiresPruning": true},
            {"version": "v1", "kind": "Service", "namespace": "guestbook",
             "name": "new", "status": "OutOfSync", "health": {"status": "Missing"}}
        ]);
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        let texts = texts(&out);
        assert!(
            texts.iter().any(|t| t
                == "ConfigMap/old is OutOfSync: in the cluster but no longer in git (requires pruning)"),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t == "Service/new is OutOfSync: in git but not created in the cluster"),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.starts_with("field-level diff")),
            "{texts:?}"
        );
    }

    #[test]
    fn out_of_sync_without_resource_health_does_not_claim_a_live_object() {
        let mut obj = healthy();
        obj.data["status"]["sync"]["status"] = json!("OutOfSync");
        obj.data["status"]["resources"] = json!([
            {"version": "v1", "kind": "Service", "namespace": "guestbook",
             "name": "web", "status": "OutOfSync"}
        ]);
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        let texts = texts(&out);
        assert!(
            texts
                .iter()
                .any(|t| t
                    == "Service/web is OutOfSync: missing from the cluster or differs from git"),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t == "field-level diff: argocd app diff guestbook"),
            "{texts:?}"
        );
    }

    #[test]
    fn headline_level_follows_the_sync_health_pair() {
        let at = |sync: &str, health: &str| {
            let mut obj = healthy();
            obj.data["status"]["sync"]["status"] = json!(sync);
            obj.data["status"]["health"]["status"] = json!(health);
            describe(&evidence(obj, Destination::Current), now_secs())[0].level
        };
        assert_eq!(at("Synced", "Healthy"), Level::Good);
        assert_eq!(at("Synced", "Progressing"), Level::Info);
        assert_eq!(at("OutOfSync", "Healthy"), Level::Warn);
        for health in ["Degraded", "Missing", "Unknown"] {
            assert_eq!(at("Synced", health), Level::Critical, "{health}");
        }
    }

    #[test]
    fn health_since_reads_the_health_transition_timestamp() {
        let mut obj = healthy();
        let now = 1_700_000_000;
        obj.data["status"]["health"]["lastTransitionTime"] = json!("2023-11-14T22:09:20Z");
        assert_eq!(health_since(&obj, now).as_deref(), Some("4m"));
    }

    #[test]
    fn health_since_is_none_without_a_usable_timestamp() {
        let missing = healthy();
        assert_eq!(health_since(&missing, 1_700_000_000), None);

        let mut unparseable = healthy();
        unparseable.data["status"]["health"]["lastTransitionTime"] = json!("not a timestamp");
        assert_eq!(health_since(&unparseable, 1_700_000_000), None);

        let mut future = healthy();
        future.data["status"]["health"]["lastTransitionTime"] = json!("2023-11-14T22:09:20Z");
        assert_eq!(health_since(&future, 1_700_000_000 - 300), None);
    }

    #[test]
    fn the_headline_names_how_long_the_current_health_has_held() {
        let now = 1_700_000_000;
        let mut obj = healthy();
        obj.data["status"]["health"]["status"] = json!("Degraded");
        obj.data["status"]["health"]["lastTransitionTime"] = json!("2023-11-14T22:09:20Z");
        let out = describe(&evidence(obj, Destination::Current), now);
        assert_eq!(
            out[0].text,
            "Application/guestbook: Synced / Degraded (since 4m)"
        );
    }

    #[test]
    fn the_headline_omits_staleness_without_a_timestamp() {
        let out = describe(&evidence(healthy(), Destination::Current), now_secs());
        assert_eq!(out[0].text, "Application/guestbook: Synced / Healthy");
    }

    #[test]
    fn a_failed_operation_is_reported_before_conditions() {
        let mut obj = healthy();
        obj.data["status"]["operationState"] =
            json!({"phase": "Failed", "message": "one or more objects failed"});
        obj.data["status"]["conditions"] =
            json!([{"type": "SyncError", "message": "could not apply"}]);
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        let summary: Vec<&str> = out
            .iter()
            .skip_while(|f| f.text != "Blocking")
            .map(|f| f.text.as_str())
            .collect();
        let operation = summary
            .iter()
            .position(|t| t.starts_with("last sync Failed"))
            .expect("operation line");
        let condition = summary
            .iter()
            .position(|t| t.starts_with("SyncError"))
            .expect("condition line");
        assert!(operation < condition, "{summary:?}");
    }

    #[test]
    fn comparison_error_wins_over_a_shared_resource_warning() {
        let mut obj = healthy();
        obj.data["status"]["conditions"] = json!([
            {"type": "SharedResourceWarning", "message": "also owned by other-app"},
            {"type": "ComparisonError", "message": "rpc error: code = Unknown"}
        ]);
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        let summary = texts(&out);
        assert!(
            summary
                .iter()
                .any(|t| t.starts_with("ComparisonError — rpc error"))
        );
        assert!(
            !summary
                .iter()
                .any(|t| t.starts_with("SharedResourceWarning"))
        );
    }

    #[test]
    fn failed_operation_is_reported() {
        let mut obj = healthy();
        obj.data["status"]["operationState"] =
            json!({"phase": "Failed", "message": "one or more objects failed"});
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        assert!(
            texts(&out)
                .iter()
                .any(|t| t == "last sync Failed — one or more objects failed")
        );
    }

    #[test]
    fn destination_name_resolves_by_context_cluster_or_arn_tail() {
        let arn = |c: &str| format!("arn:aws:eks:us-east-1:1:cluster/{c}");
        let contexts = vec![
            ("dev".to_string(), arn("eks-dev-general")),
            ("eks-dev-general".to_string(), arn("eks-dev-general")),
            ("eks-prod-general".to_string(), arn("eks-prod-general")),
            ("prod".to_string(), arn("eks-prod-general")),
            ("staging".to_string(), "staging-cluster".to_string()),
        ];
        let resolve = |n: &str| context_for_name(n, &contexts);

        assert_eq!(
            resolve("eks-dev-general").as_deref(),
            Some("eks-dev-general")
        );
        assert_eq!(
            resolve("eks-prod-general").as_deref(),
            Some("eks-prod-general")
        );
        assert_eq!(resolve("prod").as_deref(), Some("prod"));
        assert_eq!(resolve("staging-cluster").as_deref(), Some("staging"));
        let alias_only = vec![("prod".to_string(), arn("eks-prod-general"))];
        assert_eq!(
            context_for_name("eks-prod-general", &alias_only).as_deref(),
            Some("prod")
        );
        assert_eq!(resolve("general"), None);
        assert_eq!(resolve("nowhere"), None);
        assert_eq!(resolve(""), None);
    }

    #[test]
    fn ambiguous_arn_tail_does_not_resolve() {
        let contexts = vec![
            (
                "acct-a".to_string(),
                "arn:aws:eks:us-east-1:111:cluster/eks-general".to_string(),
            ),
            (
                "acct-b".to_string(),
                "arn:aws:eks:eu-west-1:222:cluster/eks-general".to_string(),
            ),
            (
                "acct-a-alias".to_string(),
                "arn:aws:eks:us-east-1:111:cluster/eks-general".to_string(),
            ),
        ];
        assert_eq!(context_for_name("eks-general", &contexts), None);
        let unique = vec![contexts[0].clone(), contexts[2].clone()];
        assert_eq!(
            context_for_name("eks-general", &unique).as_deref(),
            Some("acct-a")
        );
    }

    #[test]
    fn in_cluster_matches_an_exact_context_only() {
        let by_entry = vec![("local".to_string(), "in-cluster".to_string())];
        assert_eq!(context_for_name("in-cluster", &by_entry), None);
        let by_context = vec![("in-cluster".to_string(), "kind-local".to_string())];
        assert_eq!(
            context_for_name("in-cluster", &by_context).as_deref(),
            Some("in-cluster")
        );
        assert_eq!(
            context_for_name("kind-local", &by_context).as_deref(),
            Some("in-cluster")
        );
    }

    #[test]
    fn remote_destination_yields_no_jump_targets() {
        let ev = evidence(healthy(), Destination::Context("sandbox-east".into()));
        let out = describe(&ev, now_secs());
        assert!(out.iter().all(|f| f.target.is_none()));
        assert!(
            texts(&out)
                .iter()
                .any(|t| t == "destination sandbox-east/guestbook")
        );
    }

    #[test]
    fn current_destination_yields_a_jump_target() {
        let out = describe(&evidence(healthy(), Destination::Current), now_secs());
        let target = out.iter().find_map(|f| f.target.clone());
        assert_eq!(
            target,
            Some(Target {
                plural: "services".into(),
                namespace: Some("guestbook".into()),
                name: "guestbook-ui".into()
            })
        );
    }

    #[test]
    fn unresolved_destination_falls_back_to_the_raw_server() {
        let ev = evidence(
            healthy(),
            Destination::Unresolved("https://10.0.1.5".into()),
        );
        let out = describe(&ev, now_secs());
        assert!(
            texts(&out)
                .iter()
                .any(|t| t == "destination https://10.0.1.5/guestbook")
        );
        assert!(out.iter().all(|f| f.target.is_none()));
    }

    #[test]
    fn a_single_source_list_reads_like_a_single_source() {
        let mut obj = healthy();
        obj.data["spec"]["source"] = json!(null);
        obj.data["spec"]["sources"] = json!([
            {"repoURL": "https://example.com/repo", "path": "app", "targetRevision": "v1.2.3"}
        ]);
        assert_eq!(sources(&obj)[0].repo_url, "https://example.com/repo");
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        let texts = texts(&out);
        assert!(
            texts
                .iter()
                .any(|t| t == "path app · targetRevision v1.2.3")
        );
        assert!(texts.iter().any(|t| t.starts_with("revision ")));
    }

    #[test]
    fn sources_read_revisions_from_the_sync_result_too() {
        let mut obj = healthy();
        obj.data["spec"]["source"] = json!(null);
        obj.data["spec"]["sources"] = json!([
            {"repoURL": "harbor.example/charts", "chart": "web"},
            {"repoURL": "https://git.example/gitops.git", "ref": "values"}
        ]);
        obj.data["status"]["sync"] = json!({"status": "Synced"});
        obj.data["status"]["operationState"] = json!({
            "phase": "Running",
            "syncResult": {"revisions": ["1.2.0", "9f7a301596ed7c2e9fcb4f3067425432c30d014e"]}
        });

        let sources = sources(&obj);
        assert_eq!(sources[0].revision, "1.2.0");
        assert_eq!(
            sources[1].revision, "9f7a301596ed7c2e9fcb4f3067425432c30d014e",
            "the second source lost its revision"
        );
    }

    #[test]
    fn multi_source_without_per_source_revisions_keeps_the_application_one() {
        let mut obj = healthy();
        obj.data["spec"]["source"] = json!(null);
        obj.data["spec"]["sources"] = json!([
            {"repoURL": "harbor.example/charts", "chart": "web"},
            {"repoURL": "https://git.example/gitops.git", "ref": "values"}
        ]);
        obj.data["status"]["sync"] = json!({"status": "Synced", "revision": "abc1234"});

        let texts = texts(&describe(&evidence(obj, Destination::Current), now_secs()));
        assert!(
            texts.iter().any(|t| t == "revision abc1234"),
            "the only revision went missing: {texts:?}"
        );
    }

    #[test]
    fn an_empty_source_list_falls_back_to_the_single_source() {
        let mut obj = healthy();
        obj.data["spec"]["sources"] = json!([]);
        let sources = sources(&obj);
        assert_eq!(sources.len(), 1);
        assert_eq!(
            sources[0].repo_url,
            "https://github.com/argoproj/argocd-example-apps"
        );
    }

    #[test]
    fn every_source_is_shown_with_the_revision_deployed_from_it() {
        let mut obj = healthy();
        obj.data["spec"]["source"] = json!(null);
        obj.data["spec"]["sources"] = json!([
            {"repoURL": "harbor.example/charts", "chart": "web", "targetRevision": "1.2.0"},
            {"repoURL": "https://git.example/gitops.git", "ref": "values",
             "targetRevision": "master"}
        ]);
        obj.data["status"]["sync"] = json!({
            "status": "Synced",
            "revisions": ["1.2.0", "9f7a301596ed7c2e9fcb4f3067425432c30d014e"]
        });

        let out = describe(&evidence(obj, Destination::Current), now_secs());
        let texts = texts(&out);
        assert!(
            texts.iter().any(|t| t == "harbor.example/charts"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "https://git.example/gitops.git"),
            "the second source is missing: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t == "chart web · targetRevision 1.2.0 · revision 1.2.0"),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t == "ref values · targetRevision master · revision 9f7a301"),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.starts_with("revision ")),
            "{texts:?}"
        );
    }

    #[test]
    fn a_missing_application_says_so_instead_of_rendering_blanks() {
        let ev = Evidence {
            subject: "Application/gone".into(),
            via: None,
            owner: None,
            app: None,
            destination: Destination::Current,
            destination_namespace: String::new(),
            resources: Vec::new(),
            sync_results: Vec::new(),
        };
        let out = describe(&ev, now_secs());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "Application/gone not found");
    }

    #[test]
    fn multi_source_revisions_come_from_the_plural_field() {
        let mut obj = healthy();
        obj.data["status"]["sync"] = json!({
            "status": "Synced",
            "revisions": ["1.2.0", "9f7a301596ed7c2e9fcb4f3067425432c30d014e"]
        });
        assert_eq!(revision(&obj), "1.2.0");

        obj.data["status"]["sync"]["revision"] = json!("abc1234");
        assert_eq!(revision(&obj), "abc1234");
    }

    #[test]
    fn only_full_shas_are_abbreviated() {
        assert_eq!(
            short_revision("53e28ff20cc530b9ada2173fbbd64d48338583ba"),
            "53e28ff"
        );
        assert_eq!(short_revision("1.2.3"), "1.2.3");
        assert_eq!(short_revision("HEAD"), "HEAD");
    }

    fn managed(meta: serde_json::Value) -> DynamicObject {
        let mut m = json!({"name": "web", "namespace": "default"});
        for (k, v) in meta.as_object().expect("object") {
            m[k] = v.clone();
        }
        app(json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": m}))
    }

    #[test]
    fn tracking_annotation_names_the_application() {
        let obj = managed(json!({
            "annotations": {"argocd.argoproj.io/tracking-id": "guestbook:apps/Deployment:default/web"}
        }));
        assert_eq!(
            owner_ref(&obj),
            Some(OwnerRef {
                name: "guestbook".into(),
                namespace: None,
                source: TrackingSource::Annotation,
            })
        );
    }

    #[test]
    fn tracking_id_carries_the_application_namespace_when_prefixed() {
        let obj = managed(json!({
            "annotations": {"argocd.argoproj.io/tracking-id": "team-a_guestbook:apps/Deployment:default/web"}
        }));
        assert_eq!(
            owner_ref(&obj),
            Some(OwnerRef {
                name: "guestbook".into(),
                namespace: Some("team-a".into()),
                source: TrackingSource::Annotation,
            })
        );
    }

    #[test]
    fn instance_label_is_used_when_there_is_no_annotation() {
        for key in ["app.kubernetes.io/instance", "argocd.argoproj.io/instance"] {
            let obj = managed(json!({"labels": {key: "guestbook"}}));
            assert_eq!(
                owner_ref(&obj).map(|o| o.name),
                Some("guestbook".to_string()),
                "{key}"
            );
        }
    }

    #[test]
    fn the_annotation_wins_over_the_label() {
        let obj = managed(json!({
            "annotations": {"argocd.argoproj.io/tracking-id": "real-app:apps/Deployment:default/web"},
            "labels": {"app.kubernetes.io/instance": "truncated-na"}
        }));
        assert_eq!(owner_ref(&obj).map(|o| o.name), Some("real-app".into()));
    }

    #[test]
    fn an_untracked_object_has_no_owner() {
        assert_eq!(owner_ref(&managed(json!({}))), None);
        assert_eq!(owner_ref(&managed(json!({"labels": {"app": "web"}}))), None);
    }

    #[test]
    fn an_untracked_object_is_reported_as_unmanaged() {
        let ev = Evidence {
            subject: "Application/?".into(),
            via: Some("Deployment/web".into()),
            owner: None,
            app: None,
            destination: Destination::Current,
            destination_namespace: String::new(),
            resources: Vec::new(),
            sync_results: Vec::new(),
        };
        let out = describe(&ev, now_secs());
        assert_eq!(out[0].text, "Deployment/web is not managed by Argo CD");
        assert_eq!(out[0].level, Level::Info);
    }

    #[test]
    fn a_dangling_tracking_reference_is_a_warning() {
        let ev = Evidence {
            subject: "Application/gone".into(),
            via: Some("Deployment/web".into()),
            owner: Some(OwnerRef {
                name: "gone".into(),
                namespace: Some("argocd".into()),
                source: TrackingSource::Annotation,
            }),
            app: None,
            destination: Destination::Current,
            destination_namespace: String::new(),
            resources: Vec::new(),
            sync_results: Vec::new(),
        };
        let out = describe(&ev, now_secs());
        assert_eq!(out[0].level, Level::Warn);
        assert_eq!(
            out[0].text,
            "Deployment/web is tracked by gone, which was not found"
        );
        assert_eq!(out[1].text, "looked in namespace argocd");
    }

    #[test]
    fn a_label_only_reference_that_matches_nothing_reads_as_unmanaged() {
        let obj = managed(json!({"labels": {"app.kubernetes.io/instance": "rke2-coredns"}}));
        let owner = owner_ref(&obj).expect("label is read");
        assert_eq!(owner.source, TrackingSource::InstanceLabel);
        assert!(!owner.is_annotation());

        let ev = Evidence {
            subject: "Application/rke2-coredns".into(),
            via: Some("Deployment/rke2-coredns".into()),
            owner: Some(owner),
            app: None,
            destination: Destination::Current,
            destination_namespace: String::new(),
            resources: Vec::new(),
            sync_results: Vec::new(),
        };
        let out = describe(&ev, now_secs());
        assert_eq!(out[0].level, Level::Info);
        assert_eq!(
            out[0].text,
            "Deployment/rke2-coredns is not managed by Argo CD"
        );
        assert!(out[1].text.contains("Helm sets that label too"));
    }

    #[test]
    fn manages_matches_on_kind_group_namespace_and_name() {
        let a = healthy();
        assert!(manages(&a, "Service", "", "guestbook", "guestbook-ui"));
        assert!(!manages(&a, "Deployment", "", "guestbook", "guestbook-ui"));
        assert!(!manages(&a, "Service", "", "other", "guestbook-ui"));
        assert!(!manages(&a, "Service", "", "guestbook", "other"));
    }

    #[test]
    fn manages_does_not_confuse_kinds_from_different_groups() {
        let a = healthy();
        assert!(!manages(
            &a,
            "Service",
            "serving.knative.dev",
            "guestbook",
            "guestbook-ui"
        ));
    }

    #[test]
    fn manages_matches_cluster_scoped_objects() {
        let mut a = healthy();
        a.data["status"]["resources"] = json!([
            {"version": "v1", "kind": "ClusterRole", "name": "reader", "status": "Synced"}
        ]);
        assert!(manages(&a, "ClusterRole", "", "", "reader"));
    }

    #[test]
    fn managed_resources_keep_their_api_group() {
        let mut a = healthy();
        a.data["status"]["resources"] = json!([
            {"group": "serving.knative.dev", "version": "v1", "kind": "Service",
             "namespace": "guestbook", "name": "web", "status": "Synced"},
            {"version": "v1", "kind": "Service", "namespace": "guestbook",
             "name": "web", "status": "Synced"}
        ]);
        let rs = managed_resources(&a);
        assert_eq!(rs[0].group, "serving.knative.dev");
        assert_eq!(rs[1].group, "");
    }

    #[test]
    fn opening_from_a_managed_object_leads_the_headline_with_the_relationship() {
        let mut ev = evidence(healthy(), Destination::Current);
        ev.via = Some("Deployment/guestbook-ui".into());
        let out = describe(&ev, now_secs());
        assert_eq!(
            out[0].text,
            "Deployment/guestbook-ui is managed by Application/guestbook: Synced / Healthy"
        );
    }

    #[test]
    fn long_resource_lists_are_capped_with_a_remainder_line() {
        let mut obj = healthy();
        let many: Vec<serde_json::Value> = (0..MAX_LISTED + 3)
            .map(|i| {
                json!({"version": "v1", "kind": "ConfigMap", "namespace": "guestbook",
                       "name": format!("cm-{i}"), "status": "Synced"})
            })
            .collect();
        obj.data["status"]["resources"] = json!(many);
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        assert!(texts(&out).iter().any(|t| t == "… and 3 more"));
    }

    #[test]
    fn a_jobs_outcome_is_read_by_condition_type_not_by_order() {
        let failed = app(json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "backup-1", "namespace": "default"},
            "status": {"conditions": [
                {"type": "FailureTarget", "status": "True"},
                {"type": "Failed", "status": "True"}]}
        }));
        assert_eq!(descendant_state(&failed), "Failed");

        let complete = app(json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "backup-2", "namespace": "default"},
            "status": {"conditions": [
                {"type": "SuccessCriteriaMet", "status": "True"},
                {"type": "Complete", "status": "True"}]}
        }));
        assert_eq!(descendant_state(&complete), "Complete");
    }

    #[test]
    fn a_jobs_interim_condition_is_read_before_the_terminal_one_lands() {
        let failing = app(json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "backup-3", "namespace": "default"},
            "status": {"conditions": [{"type": "FailureTarget", "status": "True"}]}
        }));
        assert_eq!(descendant_state(&failing), "Failed");

        let succeeding = app(json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "backup-4", "namespace": "default"},
            "status": {"conditions": [{"type": "SuccessCriteriaMet", "status": "True"},
                                      {"type": "Complete", "status": "False"}]}
        }));
        assert_eq!(descendant_state(&succeeding), "Completing");
    }

    #[test]
    fn a_job_without_a_terminal_condition_has_no_state() {
        let running = app(json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "backup-5", "namespace": "default"},
            "status": {"active": 1}
        }));
        assert_eq!(descendant_state(&running), "");
    }

    fn appset(value: serde_json::Value) -> DynamicObject {
        serde_json::from_value(value).expect("valid ApplicationSet")
    }

    #[test]
    fn applicationset_status_prefers_error_over_up_to_date() {
        let error = appset(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "ApplicationSet",
            "metadata": {"name": "team-a"},
            "status": {"conditions": [
                {"type": "ResourcesUpToDate", "reason": "ApplicationSetUpToDate", "status": "True"},
                {"type": "ErrorOccurred", "status": "True", "message": "bad generator"}
            ]}
        }));
        assert_eq!(applicationset_status(&error), "Error");
        assert_eq!(applicationset_error(&error), Some("bad generator"));

        let synced = appset(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "ApplicationSet",
            "metadata": {"name": "team-b"},
            "status": {"conditions": [
                {"type": "ErrorOccurred", "status": "False", "reason": "ApplicationSetUpToDate"},
                {"type": "ParametersGenerated", "status": "True"},
                {"type": "ResourcesUpToDate", "status": "True", "reason": "ApplicationSetUpToDate"}
            ]}
        }));
        assert_eq!(applicationset_status(&synced), "Synced");
        assert_eq!(applicationset_error(&synced), None);

        let unknown = appset(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "ApplicationSet",
            "metadata": {"name": "team-c"},
            "status": {}
        }));
        assert_eq!(applicationset_status(&unknown), "Unknown");
    }

    #[test]
    fn generators_unwraps_matrix_and_merge_but_not_a_plain_generator() {
        let a = appset(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "ApplicationSet",
            "metadata": {"name": "team-a"},
            "spec": {"generators": [
                {"git": {"repoURL": "x"}},
                {"matrix": {"generators": [{"list": {}}, {"clusters": {}}]}}
            ]}
        }));
        assert_eq!(generators(&a), vec!["git", "list", "clusters"]);
    }

    #[test]
    fn generators_skips_the_selector_key() {
        let a = appset(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "ApplicationSet",
            "metadata": {"name": "team-a"},
            "spec": {"generators": [
                {"clusters": {}, "selector": {"matchLabels": {"env": "prod"}}}
            ]}
        }));
        assert_eq!(generators(&a), vec!["clusters"]);
    }

    #[test]
    fn describe_applicationset_lists_generators_and_produced_apps() {
        let a = appset(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "ApplicationSet",
            "metadata": {"name": "team-a"},
            "spec": {"generators": [{"git": {}}]},
            "status": {
                "conditions": [{"type": "ResourcesUpToDate", "status": "True"}],
                "resources": [
                    {"group": "argoproj.io", "kind": "Application", "namespace": "argocd",
                     "name": "team-a-dev", "status": "Synced", "health": {"status": "Healthy"}}
                ]
            }
        }));
        let mut resources = managed_resources(&a);
        for r in &mut resources {
            r.plural = "applications".into();
        }
        let findings = describe_applicationset(&a, "ApplicationSet/team-a", &resources);
        assert_eq!(findings[0].level, Level::Good);
        assert_eq!(findings[0].text, "ApplicationSet/team-a: Synced");
        assert!(
            findings
                .iter()
                .any(|f| f.level == Level::Heading && f.text == "Generators")
        );
        assert!(findings.iter().any(|f| f.text == "git"));
        assert!(
            findings
                .iter()
                .any(|f| f.level == Level::Heading && f.text == "Applications (1)")
        );
        let app_line = findings
            .iter()
            .find(|f| f.text.starts_with("Application/team-a-dev"))
            .expect("produced Application line");
        assert!(app_line.target.is_some());
    }

    #[test]
    fn describe_applicationset_surfaces_the_generator_error() {
        let a = appset(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "ApplicationSet",
            "metadata": {"name": "team-a"},
            "status": {"conditions": [
                {"type": "ErrorOccurred", "status": "True", "message": "invalid repo URL"}
            ]}
        }));
        let findings = describe_applicationset(&a, "ApplicationSet/team-a", &[]);
        assert_eq!(findings[0].level, Level::Critical);
        assert!(
            findings
                .iter()
                .any(|f| f.level == Level::Critical && f.text == "invalid repo URL")
        );
    }

    fn operation_section(findings: &[Finding]) -> Vec<(u8, Level, String)> {
        let start = findings
            .iter()
            .position(|f| f.level == Level::Heading && f.text == "Sync operation")
            .expect("no Sync operation section");
        findings[start + 1..]
            .iter()
            .take_while(|f| f.level != Level::Heading)
            .map(|f| (f.indent, f.level, f.text.clone()))
            .collect()
    }

    #[test]
    fn a_requested_sync_waits_for_the_controller() {
        let mut obj = healthy();
        obj.data["operation"] = json!({"sync": {"prune": false}});
        obj.data["status"]["operationState"] =
            json!({"phase": "Failed", "message": "an older failure"});
        assert!(operation_in_flight(&obj));
        assert_eq!(sync_cell(&obj), "Syncing");

        let out = describe(&evidence(obj, Destination::Current), 1_700_000_000);
        assert_eq!(
            operation_section(&out),
            vec![(
                1,
                Level::Info,
                "requested, waiting for the Argo CD controller".to_string()
            )]
        );
    }

    #[test]
    fn a_running_sync_lists_failures_and_running_hooks() {
        let mut obj = healthy();
        obj.data["status"]["operationState"] = json!({
            "phase": "Running",
            "message": "waiting for completion of hook batch/Job/migrate",
            "startedAt": "2023-11-14T22:13:08Z",
            "syncResult": {"resources": [
                {"group": "", "kind": "Service", "namespace": "guestbook", "name": "guestbook-ui",
                 "status": "Synced"},
                {"group": "apps", "kind": "Deployment", "namespace": "guestbook", "name": "web",
                 "status": "SyncFailed", "message": "admission webhook denied"},
                {"group": "batch", "kind": "Job", "namespace": "guestbook", "name": "migrate",
                 "hookType": "PreSync", "hookPhase": "Running", "status": "Synced"},
                {"group": "", "kind": "ConfigMap", "namespace": "guestbook", "name": "old",
                 "status": "Pruned"}
            ]}
        });
        assert!(operation_in_flight(&obj));
        assert_eq!(sync_cell(&obj), "Syncing");

        let out = describe(&evidence(obj, Destination::Current), 1_700_000_000);
        assert_eq!(
            operation_section(&out),
            vec![
                (1, Level::Info, "Running, started 12s ago".to_string()),
                (
                    2,
                    Level::Info,
                    "waiting for completion of hook batch/Job/migrate".to_string()
                ),
                (
                    1,
                    Level::Info,
                    "1 synced · 1 pruned · 1 failed · 1 hook running".to_string()
                ),
                (
                    1,
                    Level::Critical,
                    "Deployment/web: SyncFailed — admission webhook denied".to_string()
                ),
                (
                    1,
                    Level::Warn,
                    "Job/migrate: PreSync hook Running".to_string()
                ),
            ]
        );
        let failed = out
            .iter()
            .find(|f| f.text.starts_with("Deployment/web: SyncFailed"))
            .unwrap();
        assert_eq!(
            failed.target,
            Some(Target {
                plural: "deployments".into(),
                namespace: Some("guestbook".into()),
                name: "web".into(),
            })
        );
    }

    #[test]
    fn a_finished_sync_reports_its_result() {
        let mut obj = healthy();
        obj.data["status"]["operationState"] = json!({
            "phase": "Succeeded",
            "message": "successfully synced (all tasks run)",
            "startedAt": "2023-11-14T22:10:00Z",
            "finishedAt": "2023-11-14T22:11:20Z",
            "syncResult": {"resources": [
                {"group": "", "kind": "Service", "namespace": "guestbook", "name": "guestbook-ui",
                 "status": "Synced"}
            ]}
        });
        assert!(!operation_in_flight(&obj));
        assert_eq!(sync_cell(&obj), "Synced");

        let out = describe(&evidence(obj, Destination::Current), 1_700_000_000);
        assert_eq!(
            operation_section(&out),
            vec![
                (1, Level::Good, "Succeeded, finished 2m ago".to_string()),
                (
                    2,
                    Level::Good,
                    "successfully synced (all tasks run)".to_string()
                ),
                (1, Level::Info, "1 synced".to_string()),
            ]
        );
    }

    #[test]
    fn no_operation_means_no_sync_operation_section() {
        let out = describe(&evidence(healthy(), Destination::Current), 1_700_000_000);
        assert!(
            !out.iter().any(|f| f.text == "Sync operation"),
            "{:?}",
            texts(&out)
        );
    }

    #[test]
    fn a_failed_sync_result_in_a_remote_cluster_has_no_jump() {
        let mut obj = healthy();
        obj.data["status"]["operationState"] = json!({
            "phase": "Failed",
            "syncResult": {"resources": [
                {"group": "apps", "kind": "Deployment", "namespace": "guestbook", "name": "web",
                 "status": "SyncFailed"}
            ]}
        });
        let out = describe(
            &evidence(obj, Destination::Context("prod".into())),
            1_700_000_000,
        );
        let failed = out
            .iter()
            .find(|f| f.text == "Deployment/web: SyncFailed")
            .expect("failed row");
        assert_eq!(failed.level, Level::Critical);
        assert_eq!(failed.target, None);
    }

    #[test]
    fn a_hook_that_failed_to_apply_shows_the_failure() {
        let mut obj = healthy();
        obj.data["status"]["operationState"] = json!({
            "phase": "Running",
            "syncResult": {"resources": [
                {"group": "batch", "kind": "Job", "namespace": "guestbook", "name": "migrate",
                 "hookType": "PreSync", "hookPhase": "Running", "status": "SyncFailed",
                 "message": "Job.batch is invalid"},
                {"group": "batch", "kind": "Job", "namespace": "guestbook", "name": "seed",
                 "hookType": "PostSync", "status": "SyncFailed"}
            ]}
        });
        let out = describe(&evidence(obj, Destination::Current), 1_700_000_000);
        let section = operation_section(&out);
        assert!(
            section.contains(&(1, Level::Info, "2 failed".to_string())),
            "{section:?}"
        );
        assert!(
            section.contains(&(
                1,
                Level::Critical,
                "Job/migrate: PreSync hook Running, SyncFailed — Job.batch is invalid".to_string()
            )),
            "{section:?}"
        );
        assert!(
            section.contains(&(
                1,
                Level::Critical,
                "Job/seed: PostSync hook SyncFailed".to_string()
            )),
            "{section:?}"
        );
        assert_eq!(
            section
                .iter()
                .filter(|(_, _, t)| t.starts_with("Job/migrate"))
                .count(),
            1,
            "listed twice: {section:?}"
        );
    }

    #[test]
    fn child_app_state_renders_syncing_and_suspended_without_affecting_parent_blocking() {
        let mut parent = healthy();
        parent.data["status"]["resources"] = json!([{
            "group": "argoproj.io",
            "version": "v1alpha1",
            "kind": "Application",
            "namespace": "argocd",
            "name": "child-a",
            "status": "Synced",
            "health": {"status": "Healthy"}
        }]);
        let child = app(json!({
            "apiVersion": "argoproj.io/v1alpha1",
            "kind": "Application",
            "metadata": {
                "name": "child-a",
                "namespace": "argocd",
                "annotations": { AUTOMATED_STASH: "e30=" }
            },
            "operation": {"sync": {"prune": false}},
            "status": {
                "sync": {"status": "OutOfSync"},
                "health": {"status": "Healthy"}
            }
        }));
        let mut ev = evidence(parent, Destination::Current);
        ev.resources[0].child_state = Some(ChildAppState::from_app(&child));
        assert!(ev.resources[0].child_state.as_ref().unwrap().syncing);
        assert!(ev.resources[0].child_state.as_ref().unwrap().suspended);

        let out = describe(&ev, 1_700_000_000);
        let row = out
            .iter()
            .find(|f| f.text.starts_with("Application/child-a:"))
            .expect("child application row");
        assert_eq!(
            row.text,
            "Application/child-a: Syncing / Healthy (suspended)"
        );
        assert_eq!(row.level, Level::Warn);
        assert!(
            out.iter().any(|f| f.text.starts_with("synced and healthy")),
            "{:?}",
            texts(&out)
        );
    }

    #[test]
    fn readable_child_with_empty_status_does_not_fall_back_to_parent_status() {
        let mut parent = healthy();
        parent.data["status"]["resources"] = json!([
            {
                "group": "argoproj.io",
                "version": "v1alpha1",
                "kind": "Application",
                "namespace": "argocd",
                "name": "child-empty",
                "status": "Synced",
                "health": {"status": "Healthy"}
            },
            {
                "group": "argoproj.io",
                "version": "v1alpha1",
                "kind": "Application",
                "namespace": "argocd",
                "name": "child-unreadable",
                "status": "Synced",
                "health": {"status": "Healthy"}
            }
        ]);
        let empty_child = app(json!({
            "apiVersion": "argoproj.io/v1alpha1",
            "kind": "Application",
            "metadata": {"name": "child-empty", "namespace": "argocd"}
        }));
        let mut ev = evidence(parent, Destination::Current);
        ev.resources[0].child_state = Some(ChildAppState::from_app(&empty_child));

        let out = describe(&ev, 1_700_000_000);
        let empty_row = out
            .iter()
            .find(|f| f.text.starts_with("Application/child-empty"))
            .expect("readable empty child row");
        assert_eq!(empty_row.text, "Application/child-empty");
        assert_eq!(empty_row.level, Level::Info);

        let fallback_row = out
            .iter()
            .find(|f| f.text.starts_with("Application/child-unreadable"))
            .expect("unreadable child row");
        assert_eq!(
            fallback_row.text,
            "Application/child-unreadable: Synced / Healthy"
        );
        assert_eq!(fallback_row.level, Level::Good);
    }

    #[test]
    fn resource_ref_to_sync_json_omits_empty_group_and_namespace() {
        let namespaced = ResourceRef {
            group: "apps".into(),
            kind: "Deployment".into(),
            namespace: "prod".into(),
            name: "web".into(),
        };
        assert_eq!(namespaced.label(), "Deployment.apps/prod/web");
        assert_eq!(
            namespaced.to_sync_json(),
            json!({"group": "apps", "kind": "Deployment", "name": "web", "namespace": "prod"})
        );

        let core = ResourceRef {
            group: String::new(),
            kind: "ConfigMap".into(),
            namespace: "default".into(),
            name: "cfg".into(),
        };
        assert_eq!(core.label(), "ConfigMap/default/cfg");
        assert_eq!(
            core.to_sync_json(),
            json!({"kind": "ConfigMap", "name": "cfg", "namespace": "default"})
        );

        let cluster = ResourceRef {
            group: "rbac.authorization.k8s.io".into(),
            kind: "ClusterRole".into(),
            namespace: String::new(),
            name: "admin".into(),
        };
        assert_eq!(
            cluster.label(),
            "ClusterRole.rbac.authorization.k8s.io/admin"
        );
        assert_eq!(
            cluster.to_sync_json(),
            json!({"group": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": "admin"})
        );

        let core_cluster = ResourceRef {
            group: String::new(),
            kind: "Namespace".into(),
            namespace: String::new(),
            name: "prod".into(),
        };
        assert_eq!(core_cluster.label(), "Namespace/prod");
    }

    #[test]
    fn headline_shows_syncing_while_operation_in_flight() {
        let mut obj = healthy();
        obj.data["status"]["sync"]["status"] = json!("OutOfSync");
        obj.data["operation"] = json!({"sync": {"prune": false}});
        let out = describe(&evidence(obj, Destination::Current), now_secs());
        assert_eq!(out[0].text, "Application/guestbook: Syncing / Healthy");
        assert_eq!(out[0].level, Level::Warn);
        assert!(
            texts(&out)
                .iter()
                .any(|t| t == "OutOfSync / Healthy at 53e28ff"),
            "{:?}",
            texts(&out)
        );
    }

    #[test]
    fn child_app_row_surfaces_parent_manifest_drift_pruning_and_parent_sync() {
        let mut parent = healthy();
        parent.data["operation"] = json!({
            "sync": {
                "prune": false,
                "resources": [
                    {"group": "argoproj.io", "kind": "Application", "namespace": "argocd", "name": "child-syncing"},
                    {"kind": "ConfigMap", "namespace": "guestbook", "name": "cfg"}
                ]
            }
        });
        parent.data["status"]["resources"] = json!([
            {
                "group": "argoproj.io", "version": "v1alpha1", "kind": "Application",
                "namespace": "argocd", "name": "child-drift",
                "status": "OutOfSync", "health": {"status": "Healthy"}
            },
            {
                "group": "argoproj.io", "version": "v1alpha1", "kind": "Application",
                "namespace": "argocd", "name": "child-prune",
                "status": "OutOfSync", "requiresPruning": true, "health": {"status": "Healthy"}
            },
            {
                "group": "argoproj.io", "version": "v1alpha1", "kind": "Application",
                "namespace": "argocd", "name": "child-syncing",
                "status": "OutOfSync", "health": {"status": "Healthy"}
            },
            {
                "version": "v1", "kind": "ConfigMap", "namespace": "guestbook", "name": "cfg",
                "status": "OutOfSync"
            },
            {
                "version": "v1", "kind": "Service", "namespace": "guestbook", "name": "guestbook-ui",
                "status": "Synced", "health": {"status": "Healthy"}
            }
        ]);

        let synced_child = app(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "Application",
            "metadata": {"name": "child", "namespace": "argocd"},
            "status": {"sync": {"status": "Synced"}, "health": {"status": "Healthy"}}
        }));
        let suspended_child = app(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "Application",
            "metadata": {
                "name": "child-prune", "namespace": "argocd",
                "annotations": { AUTOMATED_STASH: "e30=" }
            },
            "status": {"sync": {"status": "Synced"}, "health": {"status": "Healthy"}}
        }));

        let mut ev = evidence(parent, Destination::Current);
        ev.resources[0].child_state = Some(ChildAppState::from_app(&synced_child));
        ev.resources[1].child_state = Some(ChildAppState::from_app(&suspended_child));
        ev.resources[2].child_state = Some(ChildAppState::from_app(&synced_child));

        let out = describe(&ev, 1_700_000_000);
        let row = |prefix: &str| {
            out.iter()
                .find(|f| f.text.starts_with(prefix))
                .unwrap_or_else(|| panic!("missing {prefix:?} in {:?}", texts(&out)))
        };

        let drift = row("Application/child-drift:");
        assert_eq!(
            drift.text,
            "Application/child-drift: Synced / Healthy (manifest OutOfSync)"
        );
        assert_eq!(drift.level, Level::Warn);

        let prune = row("Application/child-prune:");
        assert_eq!(
            prune.text,
            "Application/child-prune: Synced / Healthy (manifest requires pruning, suspended)"
        );
        assert_eq!(prune.level, Level::Warn);

        let syncing_child = row("Application/child-syncing:");
        assert_eq!(
            syncing_child.text,
            "Application/child-syncing: Synced / Healthy (syncing in parent)"
        );
        assert_eq!(syncing_child.level, Level::Warn);

        let cfg = row("ConfigMap/cfg:");
        assert_eq!(cfg.text, "ConfigMap/cfg: Syncing");
        assert_eq!(cfg.level, Level::Warn);

        let svc = row("Service/guestbook-ui:");
        assert_eq!(svc.text, "Service/guestbook-ui: Synced / Healthy");
        assert_eq!(svc.level, Level::Good);
    }

    #[test]
    fn pending_full_sync_does_not_inherit_previous_selective_sync_resources() {
        let mut obj = healthy();
        obj.data["operation"] = json!({"sync": {"prune": false}});
        obj.data["status"]["operationState"] = json!({
            "phase": "Succeeded",
            "operation": {
                "sync": {
                    "resources": [
                        {"kind": "Service", "namespace": "guestbook", "name": "guestbook-ui"}
                    ]
                }
            }
        });
        assert!(operation_sync_resources(&obj).is_empty());

        obj.data["operation"] = Value::Null;
        obj.data["status"]["operationState"]["phase"] = json!("Running");
        let running = operation_sync_resources(&obj);
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].name, "guestbook-ui");
    }
}
