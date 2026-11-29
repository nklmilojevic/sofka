//! Per-kind column definitions and cell extraction from DynamicObjects.
//!
//! This is the "render" layer of the original k9s, reimagined: instead of a
//! hand-written renderer per resource, known kinds get curated columns and
//! everything else falls back to NAME/AGE pulled from metadata.

#[path = "columns_metrics.rs"]
mod metrics;
pub(crate) use metrics::NO_LOAD;
pub use metrics::{MetricColumn, NodeLoad, NodeLoads};

use std::borrow::Cow;
use std::cell::OnceCell;

use k8s_openapi::jiff::Timestamp;
use kube::core::DynamicObject;
use serde_json::Value;

/// Curated extractors borrow values that already live in the Kubernetes
/// object and own only derived/formatted values. Cached full rows convert the
/// result once; one-column filter/sort probes can consume borrowed text.
type CellFn = for<'a> fn(&CellContext<'a>) -> Cow<'a, str>;

struct Column {
    header: &'static str,
    extract: CellFn,
    is_status: bool,
    /// Only shown in wide mode (`w`), like kubectl's `-o wide` extras.
    wide: bool,
    /// A `used/limit (N%)` cell for this resource of a NodePool's
    /// `status.resources`: sorts by the raw quantity used, and the table tints
    /// it by the utilization thresholds the percentage crosses.
    usage: Option<&'static str>,
}

/// Per-row scratch space shared by every column extractor for that row.
///
/// The derived values are lazy and computed at most once per row, because
/// several columns are backed by the *same* expensive derivation: READY,
/// STATUS and RESTARTS all come from `pod_summary`, and five Helm columns all
/// come from `helm::decode` (base64 x2 + gunzip + a full JSON parse). Eagerly
/// per column, a Helm row cost ~134 us against ~3 us for a pod row; the whole
/// difference was decoding the same Secret five times and discarding four.
///
/// `age` is lazy for the same reason in reverse — most rows are rendered by
/// column sets that never read it, and it costs a `Timestamp::now()` plus a
/// formatted `String`.
struct CellContext<'a> {
    obj: &'a DynamicObject,
    data: &'a Value,
    name: &'a str,
    /// Wall clock for the frame this row belongs to, epoch seconds. Read by
    /// every elapsed-time cell so one row cannot straddle a second boundary
    /// mid-render and show AGE `59s` above DURATION measured a tick later.
    now: i64,
    age: OnceCell<String>,
    pod: OnceCell<(String, String, String)>,
    helm: OnceCell<Option<crate::helm::Summary>>,
    node_roles: Option<std::sync::Arc<crate::config::NodeRoles>>,
}

impl<'a> CellContext<'a> {
    fn new(obj: &'a DynamicObject, now: i64) -> Self {
        CellContext {
            obj,
            data: &obj.data,
            name: obj.metadata.name.as_deref().unwrap_or_default(),
            now,
            age: OnceCell::new(),
            pod: OnceCell::new(),
            helm: OnceCell::new(),
            node_roles: None,
        }
    }

    fn age(&self) -> &str {
        self.age.get_or_init(|| age(self.obj, self.now))
    }

    /// `(READY, STATUS, RESTARTS)` — one walk of `containerStatuses` for all
    /// three columns.
    fn pod(&self) -> &(String, String, String) {
        self.pod.get_or_init(|| pod_summary(self.obj))
    }

    /// The decoded Helm release backing this row's Secret, decoded once.
    fn helm(&self) -> Option<&crate::helm::Summary> {
        self.helm
            .get_or_init(|| crate::helm::decode_summary(self.obj))
            .as_ref()
    }
}

const fn column(header: &'static str, extract: CellFn) -> Column {
    Column {
        header,
        extract,
        is_status: false,
        wide: false,
        usage: None,
    }
}

const fn status_column(header: &'static str, extract: CellFn) -> Column {
    Column {
        header,
        extract,
        is_status: true,
        wide: false,
        usage: None,
    }
}

const fn wide_column(header: &'static str, extract: CellFn) -> Column {
    Column {
        header,
        extract,
        is_status: false,
        wide: true,
        usage: None,
    }
}

const fn usage_column(header: &'static str, resource: &'static str, extract: CellFn) -> Column {
    Column {
        header,
        extract,
        is_status: false,
        wide: false,
        usage: Some(resource),
    }
}

const POD_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("READY", col_pod_ready),
    status_column("STATUS", col_pod_status),
    column("RESTARTS", col_pod_restarts),
    wide_column("IP", col_pod_ip),
    wide_column("NODE", col_pod_node),
    column("AGE", col_age),
];

const DEPLOYMENT_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("READY", col_deploy_ready),
    status_column("STATUS", col_deploy_status),
    column("UP-TO-DATE", col_deploy_updated),
    column("AVAILABLE", col_deploy_available),
    column("AGE", col_age),
];

const REPLICASET_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("DESIRED", col_rs_desired),
    column("CURRENT", col_rs_current),
    column("READY", col_rs_ready),
    status_column("STATUS", col_rs_status),
    column("AGE", col_age),
];

const STATEFULSET_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("READY", col_sts_ready),
    status_column("STATUS", col_sts_status),
    column("AGE", col_age),
];

const DAEMONSET_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("DESIRED", col_ds_desired),
    column("CURRENT", col_ds_current),
    column("READY", col_ds_ready),
    column("AVAILABLE", col_ds_available),
    status_column("STATUS", col_ds_status),
    column("AGE", col_age),
];

const SERVICE_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("TYPE", col_service_type),
    column("CLUSTER-IP", col_service_cluster_ip),
    column("EXTERNAL-IP", col_service_external_ip),
    column("PORTS", col_service_ports),
    column("AGE", col_age),
];

const NODE_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("STATUS", col_node_status),
    column("ROLES", col_node_roles),
    column("TAINTS", col_node_taints),
    column("VERSION", col_node_version),
    wide_column("INTERNAL-IP", col_node_internal_ip),
    wide_column("EXTERNAL-IP", col_node_external_ip),
    wide_column("LABELS", col_node_labels),
    column("AGE", col_age),
];

const CSR_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("SIGNER", col_csr_signer),
    column("REQUESTOR", col_csr_requestor),
    status_column("CONDITION", col_csr_condition),
    column("AGE", col_age),
];

const NAMESPACE_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("STATUS", col_namespace_status),
    column("AGE", col_age),
];

const CONFIGMAP_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("DATA", col_configmap_data),
    column("AGE", col_age),
];

const SECRET_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("TYPE", col_secret_type),
    column("DATA", col_secret_data),
    column("AGE", col_age),
];

const JOB_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("STATUS", col_job_status),
    column("COMPLETIONS", col_job_completions),
    column("DURATION", col_job_duration),
    column("AGE", col_age),
];

const CRONJOB_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("STATUS", col_cronjob_status),
    column("SCHEDULE", col_cronjob_schedule),
    column("SUSPEND", col_cronjob_suspend),
    column("ACTIVE", col_cronjob_active),
    column("LAST-SCHEDULE", col_cronjob_last_schedule),
    column("AGE", col_age),
];

const EVENT_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("LAST-SEEN", col_event_last_seen),
    column("TYPE", col_event_type),
    column("REASON", col_event_reason),
    column("OBJECT", col_event_object),
    column("MESSAGE", col_event_message),
    column("COUNT", col_event_count),
    column("AGE", col_age),
];

const HPA_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("REFERENCE", col_hpa_reference),
    column("TARGETS", col_hpa_targets),
    column("MINPODS", col_hpa_minpods),
    column("MAXPODS", col_hpa_maxpods),
    column("REPLICAS", col_hpa_replicas),
    column("AGE", col_age),
];

const PVC_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("STATUS", col_pvc_status),
    column("VOLUME", col_pvc_volume),
    column("CAPACITY", col_pvc_capacity),
    column("AGE", col_age),
];

const PV_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("CAPACITY", col_pv_capacity),
    status_column("STATUS", col_pv_status),
    column("CLAIM", col_pv_claim),
    column("AGE", col_age),
];

const INGRESS_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("CLASS", col_ingress_class),
    column("HOSTS", col_ingress_hosts),
    column("ADDRESS", col_ingress_address),
    column("AGE", col_age),
];

const HTTPROUTE_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("HOSTNAMES", col_httproute_hostnames),
    column("ROUTES", col_httproute_routes),
    column("AGE", col_age),
];

const ENDPOINT_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("ENDPOINTS", col_endpoint_count),
    column("AGE", col_age),
];

const CRD_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("GROUP", col_crd_group),
    column("KIND", col_crd_kind),
    column("VERSIONS", col_crd_versions),
    column("SCOPE", col_crd_scope),
    column("AGE", col_age),
];

const FLUX_OBJECT_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("READY", col_flux_ready),
    column("SUSPENDED", col_flux_suspended),
    column("MESSAGE", col_flux_message),
    column("REVISION", col_flux_revision),
    column("AGE", col_age),
];

const FLUX_SOURCE_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("READY", col_flux_ready),
    column("SUSPENDED", col_flux_suspended),
    column("MESSAGE", col_flux_message),
    column("REVISION", col_flux_source_revision),
    column("URL", col_flux_source_url),
    column("AGE", col_age),
];

const FLUX_OPERATOR_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("READY", col_flux_ready),
    column("SUSPENDED", col_flux_operator_suspended),
    column("MESSAGE", col_flux_message),
    column("REVISION", col_flux_revision),
    column("RESOURCES", col_flux_inventory),
    column("AGE", col_age),
];

const TERRAFORM_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("READY", col_flux_ready),
    column("SUSPENDED", col_flux_suspended),
    column("MESSAGE", col_flux_message),
    column("REVISION", col_terraform_revision),
    column("PLAN", col_terraform_plan),
    column("AGE", col_age),
];

const FLUX_INPUT_PROVIDER_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("READY", col_flux_ready),
    column("SUSPENDED", col_flux_operator_suspended),
    column("MESSAGE", col_flux_message),
    column("REVISION", col_flux_exported_revision),
    column("INPUTS", col_flux_exported_inputs),
    column("AGE", col_age),
];

/// Karpenter NodePools: what they launch, how much of their limits they hold,
/// and how many nodes a disruption may take at once.
const NODEPOOL_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("NODECLASS", col_nodepool_nodeclass),
    column("NODES", col_nodepool_nodes),
    usage_column("CPU", "cpu", col_nodepool_cpu),
    usage_column("MEMORY", "memory", col_nodepool_memory),
    column("BUDGET", col_nodepool_budget),
    status_column("READY", col_flux_ready),
    column("AGE", col_age),
];

/// Karpenter NodeClaims: which pool launched what, where, and whether
/// disruption has its eye on it.
const NODECLAIM_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("POOL", col_nodeclaim_pool),
    column("INSTANCE", col_nodeclaim_instance),
    column("CAPACITY", col_nodeclaim_capacity),
    column("ZONE", col_nodeclaim_zone),
    column("NODE", col_nodeclaim_node),
    status_column("READY", col_flux_ready),
    column("DRIFTED", col_nodeclaim_drifted),
    column("CONSOLIDATABLE", col_nodeclaim_consolidatable),
    column("AGE", col_age),
];

const DEFAULT_COLUMNS: &[Column] = &[column("NAME", col_name), column("AGE", col_age)];

/// The `:workloads` view lists several kinds at once; each cell reads the
/// row's own kind from its `kind` field.
const WORKLOAD_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("KIND", col_workload_kind),
    column("READY", col_workload_ready),
    status_column("STATUS", col_workload_status),
    column("AGE", col_age),
];

/// The `:ns-resources` view: one row per kind with objects in the namespace.
const NS_RESOURCE_COLUMNS: &[Column] = &[
    column("KIND", col_ns_resource_kind),
    column("GROUP", col_ns_resource_group),
    column("COUNT", col_ns_resource_count),
];

/// The `:api-resources` view: one row per discovered listable API resource.
const API_RESOURCE_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    column("ALIASES", col_api_resource_aliases),
    column("APIVERSION", col_api_resource_api_version),
    column("SCOPE", col_api_resource_scope),
    column("KIND", col_api_resource_kind),
    wide_column("SCALABLE", col_api_resource_scalable),
];

/// One row per release, at its latest revision — like `helm list`. Backed by
/// the release storage `Secret`s (see `crate::helm`), not a real discovered
/// resource kind.
const HELM_COLUMNS: &[Column] = &[
    column("NAME", col_helm_name),
    column("REVISION", col_helm_revision),
    status_column("STATUS", col_helm_status),
    column("CHART", col_helm_chart),
    column("APP VERSION", col_helm_app_version),
    column("UPDATED", col_helm_updated),
];

/// Every revision of one release — like `helm history <release>`.
const HELM_HISTORY_COLUMNS: &[Column] = &[
    column("REVISION", col_helm_revision),
    status_column("STATUS", col_helm_status),
    column("CHART", col_helm_chart),
    column("APP VERSION", col_helm_app_version),
    column("DESCRIPTION", col_helm_description),
    column("UPDATED", col_helm_updated),
];

/// Every revision of one workload — like `kubectl rollout history`. Backed
/// by ReplicaSets or ControllerRevisions (see `crate::rollout`). STATUS is
/// filled in by the app from the other revisions.
const ROLLOUT_HISTORY_COLUMNS: &[Column] = &[
    column("REVISION", col_rollout_revision),
    status_column("STATUS", col_rollout_status),
    column("IMAGES", col_rollout_images),
    column("CHANGE-CAUSE", col_rollout_change_cause),
    column("AGE", col_age),
];

const ARGOCD_APP_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("SYNC", col_argocd_sync),
    column("HEALTH", col_argocd_health),
    column("REVISION", col_argocd_revision),
    column("AUTO-SYNC", col_argocd_auto_sync),
    column("AGE", col_age),
];

const ARGOCD_APPSET_COLUMNS: &[Column] = &[
    column("NAME", col_name),
    status_column("STATUS", col_argocd_appset_status),
    column("GENERATORS", col_argocd_appset_generators),
    column("APPS", col_argocd_appset_apps),
    column("AGE", col_age),
];

fn columns_for(group: &str, plural: &str) -> &'static [Column] {
    match (group, plural) {
        ("", "pods") => POD_COLUMNS,
        ("apps" | "extensions", "deployments") => DEPLOYMENT_COLUMNS,
        ("apps" | "extensions", "replicasets") => REPLICASET_COLUMNS,
        ("apps", "statefulsets") => STATEFULSET_COLUMNS,
        ("apps" | "extensions", "daemonsets") => DAEMONSET_COLUMNS,
        ("", "services") => SERVICE_COLUMNS,
        ("", "nodes") => NODE_COLUMNS,
        ("", "namespaces") => NAMESPACE_COLUMNS,
        ("certificates.k8s.io", "certificatesigningrequests") => CSR_COLUMNS,
        ("", "configmaps") => CONFIGMAP_COLUMNS,
        ("", "secrets") => SECRET_COLUMNS,
        ("batch", "jobs") => JOB_COLUMNS,
        ("batch", "cronjobs") => CRONJOB_COLUMNS,
        ("" | "events.k8s.io", "events") => EVENT_COLUMNS,
        ("autoscaling", "horizontalpodautoscalers") => HPA_COLUMNS,
        ("", "persistentvolumeclaims") => PVC_COLUMNS,
        ("", "persistentvolumes") => PV_COLUMNS,
        ("networking.k8s.io" | "extensions", "ingresses") => INGRESS_COLUMNS,
        ("gateway.networking.k8s.io", "httproutes") => HTTPROUTE_COLUMNS,
        ("", "endpoints") => ENDPOINT_COLUMNS,
        ("apiextensions.k8s.io", "customresourcedefinitions") => CRD_COLUMNS,
        ("kustomize.toolkit.fluxcd.io", "kustomizations")
        | ("helm.toolkit.fluxcd.io", "helmreleases") => FLUX_OBJECT_COLUMNS,
        (
            "source.toolkit.fluxcd.io",
            "gitrepositories" | "helmrepositories" | "ocirepositories" | "buckets",
        ) => FLUX_SOURCE_COLUMNS,
        ("fluxcd.controlplane.io", "resourcesets" | "fluxinstances") => FLUX_OPERATOR_COLUMNS,
        ("fluxcd.controlplane.io", "resourcesetinputproviders") => FLUX_INPUT_PROVIDER_COLUMNS,
        ("infra.contrib.fluxcd.io", "terraforms") => TERRAFORM_COLUMNS,
        ("karpenter.sh", "nodepools") => NODEPOOL_COLUMNS,
        ("karpenter.sh", "nodeclaims") => NODECLAIM_COLUMNS,
        ("argoproj.io", "applications") => ARGOCD_APP_COLUMNS,
        ("argoproj.io", "applicationsets") => ARGOCD_APPSET_COLUMNS,
        ("", "helm") => HELM_COLUMNS,
        ("", "workloads") => WORKLOAD_COLUMNS,
        ("", "ns-resources") => NS_RESOURCE_COLUMNS,
        ("", "api-resources") => API_RESOURCE_COLUMNS,
        ("", "helmhistory") => HELM_HISTORY_COLUMNS,
        ("apps", crate::rollout::VIEW) => ROLLOUT_HISTORY_COLUMNS,
        _ => DEFAULT_COLUMNS,
    }
}

/// Whether the API group and plural have curated columns beyond NAME/AGE.
/// Other kinds can use the CRD printer-column fallback.
pub fn has_curated(group: &str, plural: &str) -> bool {
    columns_for(group, plural).as_ptr() != DEFAULT_COLUMNS.as_ptr()
}

/// The full curated headers for a kind (wide columns included), excluding the
/// leading NAMESPACE column (the table view prepends that when listing across
/// namespaces). Live views go through [`ViewSpec`] instead, which folds in
/// user views, printer columns, and wide-mode filtering.
#[cfg(test)]
pub fn headers(group: &str, plural: &str) -> Vec<&'static str> {
    columns_for(group, plural)
        .iter()
        .map(|c| c.header)
        .collect()
}

/// Cells for one object, aligned with [`headers`]. The 2nd return value is the
/// index of the column that should be colorized as a status (or None).
#[cfg(test)]
pub fn cells(
    obj: &DynamicObject,
    group: &str,
    plural: &str,
    now: i64,
) -> (Vec<String>, Option<usize>) {
    let ctx = CellContext::new(obj, now);
    let columns = columns_for(group, plural);
    let values = columns
        .iter()
        .map(|c| (c.extract)(&ctx).into_owned())
        .collect();
    let status_idx = columns.iter().position(|c| c.is_status);
    (values, status_idx)
}

/// The resolved column layout for one table view: the kind's curated columns,
/// overlaid with (or replaced by) a user-configured view — or CRD printer
/// columns when the kind is unknown — then filtered by wide mode. Built once
/// per view change, never per row.
pub struct ViewSpec {
    group: String,
    plural: String,
    columns: Vec<SpecColumn>,
    status_idx: Option<usize>,
    node_roles: Option<std::sync::Arc<crate::config::NodeRoles>>,
}

struct SpecColumn {
    header: String,
    source: SpecSource,
    original_header: String,
    width: Option<u16>,
    align: Option<crate::views::Align>,
    is_status: bool,
    wide: bool,
    usage: Option<&'static str>,
}

enum SpecSource {
    Curated(CellFn),
    User(crate::views::UserColumn),
    Server {
        index: usize,
        column: crate::server_table::Column,
    },
}

fn spec_curated(c: &Column) -> SpecColumn {
    SpecColumn {
        header: c.header.to_string(),
        source: SpecSource::Curated(c.extract),
        original_header: c.header.into(),
        width: None,
        align: None,
        is_status: c.is_status,
        wide: c.wide,
        usage: c.usage,
    }
}

fn spec_user(uc: &crate::views::UserColumn) -> SpecColumn {
    SpecColumn {
        header: uc.header.clone(),
        is_status: matches!(
            uc.kind,
            crate::views::ColumnKind::Status | crate::views::ColumnKind::Condition
        ),
        wide: uc.wide,
        source: SpecSource::User(uc.clone()),
        original_header: uc.header.clone(),
        width: uc.width,
        align: uc.align,
        usage: None,
    }
}

fn column_supported(group: &str, plural: &str, column: &crate::views::UserColumn) -> bool {
    match column.kind {
        crate::views::ColumnKind::Metric(metric) => metric.supported(group, plural),
        crate::views::ColumnKind::Builtin => columns_for(group, plural)
            .iter()
            .any(|c| c.header == column.pointer),
        _ => true,
    }
}

pub fn view_warnings(group: &str, plural: &str, user: Option<&crate::views::View>) -> Vec<String> {
    user.into_iter().flat_map(|v| &v.columns)
        .filter(|c| !column_supported(group, plural, c))
        .map(|c| format!("view {group}/{plural}: column {} is not available for this resource; column skipped", c.header))
        .collect()
}

/// Resolve the columns for a view. `user` is the explicit view configured for
/// the kind; `crd` is the printer-column fallback, consulted only when the
/// user view defines no columns and this API resource has no curated ones.
pub fn build_spec(
    group: &str,
    plural: &str,
    user: Option<&crate::views::View>,
    crd: Option<&crate::views::View>,
    wide: bool,
) -> ViewSpec {
    let mut cols: Vec<SpecColumn> = columns_for(group, plural)
        .iter()
        .map(spec_curated)
        .collect();
    // A user view only counts as explicit column config when it has columns —
    // a sort-only view (or one whose columns all failed validation) still
    // benefits from the printer-column fallback.
    let view = match user {
        Some(v) if !v.columns.is_empty() => Some(v),
        _ => {
            if has_curated(group, plural) {
                None
            } else {
                crd
            }
        }
    };
    let explicit_layout = view.is_some_and(|v| {
        v.columns.iter().any(|c| {
            column_supported(group, plural, c)
                && matches!(
                    c.kind,
                    crate::views::ColumnKind::Metric(_) | crate::views::ColumnKind::Builtin
                )
        })
    });
    let user_column = |uc: &crate::views::UserColumn| {
        if !column_supported(group, plural, uc) {
            return None;
        }
        if uc.kind == crate::views::ColumnKind::Builtin {
            let c = columns_for(group, plural)
                .iter()
                .find(|c| c.header == uc.pointer)?;
            let mut sc = spec_curated(c);
            sc.header = uc.header.clone();
            sc.wide = uc.wide;
            sc.width = uc.width;
            sc.align = uc.align;
            Some(sc)
        } else {
            Some(spec_user(uc))
        }
    };
    if let Some(v) = view {
        if v.replace && v.columns.iter().any(|c| column_supported(group, plural, c)) {
            cols = v.columns.iter().filter_map(user_column).collect();
        } else {
            for uc in &v.columns {
                let Some(sc) = user_column(uc) else {
                    continue;
                };
                match cols.iter().position(|c| c.header == sc.header) {
                    // A matching header replaces the curated column in place.
                    Some(i) => cols[i] = sc,
                    // New columns land before a trailing AGE so it stays last.
                    None => {
                        let at = if cols.last().is_some_and(|c| c.header == "AGE") {
                            cols.len() - 1
                        } else {
                            cols.len()
                        };
                        cols.insert(at, sc);
                    }
                }
            }
        }
    }
    if (!explicit_layout || !view.is_some_and(|v| v.replace))
        && group.is_empty()
        && matches!(plural, "pods" | "nodes")
    {
        let mut defaults = Vec::new();
        if plural == "nodes" {
            defaults.push(("PODS", MetricColumn::NodePods));
        }
        defaults.extend([("CPU", MetricColumn::Cpu), ("MEM", MetricColumn::Memory)]);
        if plural == "nodes" {
            defaults.extend([
                ("%CPU", MetricColumn::NodeCpuUtilization),
                ("%MEM", MetricColumn::NodeMemoryUtilization),
                ("%CPU/R", MetricColumn::NodeRequest("cpu")),
                ("%MEM/R", MetricColumn::NodeRequest("memory")),
                ("%CPU/L", MetricColumn::NodeLimit("cpu")),
                ("%MEM/L", MetricColumn::NodeLimit("memory")),
            ]);
        }
        for (header, metric) in defaults {
            if cols.iter().any(|c| c.header == header || matches!(&c.source, SpecSource::User(uc) if uc.kind == crate::views::ColumnKind::Metric(metric))) {
                continue;
            }
            cols.push(spec_user(&crate::views::UserColumn {
                header: header.into(),
                pointer: String::new(),
                fallback_pointers: Vec::new(),
                kind: crate::views::ColumnKind::Metric(metric),
                wide: matches!(metric, MetricColumn::NodeLimit(_)),
                width: None,
                align: None,
                condition_match: crate::views::ConditionMatch::Type,
                condition_field: None,
                default: None,
                regex: None,
            }));
        }
    }
    cols.retain(|c| wide || !c.wide);
    let status_idx = cols.iter().position(|c| c.is_status);
    ViewSpec {
        group: group.to_string(),
        plural: plural.to_string(),
        columns: cols,
        status_idx,
        node_roles: None,
    }
}

/// Use server columns for an otherwise generic resource view.
pub fn build_table_spec(
    group: &str,
    plural: &str,
    columns: &[crate::server_table::Column],
    wide: bool,
) -> ViewSpec {
    let fallback = columns_for("", "");
    let mut resolved: Vec<SpecColumn> = columns
        .iter()
        .enumerate()
        .filter(|(_, col)| wide || col.priority <= 0)
        .map(|(index, column)| {
            let header = column.name.to_uppercase();
            let local = fallback.iter().find(|c| c.header == header);
            if let Some(local) = local {
                return spec_curated(local);
            }
            SpecColumn {
                header: header.clone(),
                original_header: header,
                source: SpecSource::Server {
                    index,
                    column: column.clone(),
                },
                width: None,
                align: column.numeric().then_some(crate::views::Align::Right),
                is_status: false,
                wide: column.priority > 0,
                usage: None,
            }
        })
        .collect();
    if !resolved.iter().any(|col| col.header == "NAME") {
        resolved.insert(0, spec_curated(&fallback[0]));
    }
    ViewSpec {
        group: group.into(),
        plural: plural.into(),
        columns: resolved,
        status_idx: None,
        node_roles: None,
    }
}

impl ViewSpec {
    pub(crate) fn set_node_roles(&mut self, sources: std::sync::Arc<crate::config::NodeRoles>) {
        if self.group.is_empty() && self.plural == "nodes" {
            self.node_roles = Some(sources);
        }
    }

    fn cell_context<'a>(&self, obj: &'a DynamicObject, now: i64) -> CellContext<'a> {
        let mut ctx = CellContext::new(obj, now);
        ctx.node_roles = self.node_roles.clone();
        ctx
    }

    pub fn metric_at(&self, idx: usize) -> Option<MetricColumn> {
        match &self.columns.get(idx)?.source {
            SpecSource::User(uc) => match uc.kind {
                crate::views::ColumnKind::Metric(metric) => Some(metric),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether the column at `idx` is a curated `used/limit (N%)` cell.
    pub fn usage_at(&self, idx: usize) -> bool {
        self.columns.get(idx).is_some_and(|c| c.usage.is_some())
    }

    pub fn metric(&self, header: &str) -> Option<MetricColumn> {
        self.metric_at(self.header_index(header)?)
    }

    pub fn formatted_quantity_column(&self, header: &str) -> Option<&crate::views::UserColumn> {
        match &self.columns.get(self.header_index(header)?)?.source {
            SpecSource::User(column)
                if matches!(column.kind, crate::views::ColumnKind::QuantityFormat(_)) =>
            {
                Some(column)
            }
            _ => None,
        }
    }

    pub fn canonical_header(&self, idx: usize) -> Option<&str> {
        if self.metric_at(idx).is_some() {
            return None;
        }
        Some(&self.columns.get(idx)?.original_header)
    }

    /// Whether `header`'s sort key depends on `now` (AGE, running-job
    /// DURATION, user `time` columns) and so can't be cached by
    /// resourceVersion alone.
    pub fn is_time_sort(&self, header: &str, plural: &str) -> bool {
        let idx = match self.header_index(header) {
            Some(i) => i,
            None => return false,
        };
        if let SpecSource::User(uc) = &self.columns[idx].source {
            return uc.kind == crate::views::ColumnKind::Time;
        }
        if matches!(self.columns[idx].source, SpecSource::Server { .. }) {
            return false;
        }
        match self.canonical_header(idx) {
            Some("AGE") => true,
            Some("DURATION") if plural == "jobs" => true,
            _ => false,
        }
    }

    pub fn headers(&self) -> Vec<String> {
        self.columns.iter().map(|c| c.header.clone()).collect()
    }

    /// Cells for one object, aligned with [`Self::headers`], plus the index
    /// of the status column (if any).
    pub fn cells(&self, obj: &DynamicObject, now: i64) -> (Vec<String>, Option<usize>) {
        let (cells, status_idx, _) = self.cells_with_helm_time(obj, now, None);
        (cells, status_idx)
    }

    /// Keep the deployment timestamp from the same decode used by the row.
    pub(crate) fn cells_with_helm_time(
        &self,
        obj: &DynamicObject,
        now: i64,
        server: Option<&[serde_json::Value]>,
    ) -> (Vec<String>, Option<usize>, Option<i64>) {
        let ctx = self.cell_context(obj, now);
        let values = self
            .columns
            .iter()
            .map(|c| match &c.source {
                SpecSource::Curated(extract) => extract(&ctx).into_owned(),
                SpecSource::User(uc) => crate::views::render_cell(obj, uc, now),
                SpecSource::Server { index, .. } => {
                    crate::server_table::render(server.and_then(|cells| cells.get(*index)))
                }
            })
            .collect();
        let helm_time = ctx
            .helm
            .get()
            .and_then(Option::as_ref)
            .and_then(|r| r.last_deployed_secs);
        (values, self.status_idx, helm_time)
    }

    /// See [`volatile_cell`]. User `time` columns re-render every frame too:
    /// their humanized elapsed value drifts with wall time.
    pub fn volatile(
        &self,
        obj: &DynamicObject,
        plural: &str,
        idx: usize,
        now: i64,
    ) -> Option<String> {
        let col = self.columns.get(idx)?;
        match &col.source {
            SpecSource::User(uc) if uc.kind == crate::views::ColumnKind::Time => {
                Some(crate::views::render_cell(obj, uc, now))
            }
            SpecSource::User(_) | SpecSource::Server { .. } => None,
            SpecSource::Curated(_) => volatile_cell(obj, plural, &col.original_header, now),
        }
    }

    /// Refresh elapsed time from cached release metadata without another decode.
    pub(crate) fn volatile_cached(
        &self,
        obj: &DynamicObject,
        plural: &str,
        idx: usize,
        now: i64,
        helm_time: Option<i64>,
    ) -> Option<String> {
        let col = self.columns.get(idx)?;
        if matches!(plural, "helm" | "helmhistory")
            && col.original_header == "UPDATED"
            && matches!(col.source, SpecSource::Curated(_))
        {
            Some(helm_updated(helm_time, now))
        } else {
            self.volatile(obj, plural, idx, now)
        }
    }

    /// Index of `header`'s column (case-insensitive), without allocating the
    /// header list.
    pub fn header_index(&self, header: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.header.eq_ignore_ascii_case(header))
    }

    /// The single cell at `idx` for one object, without rendering the rest
    /// of the row. Curated JSON/name cells borrow from `obj`; user columns
    /// and computed curated cells remain owned.
    pub fn cell_at<'a>(
        &self,
        obj: &'a DynamicObject,
        idx: usize,
        now: i64,
    ) -> Option<Cow<'a, str>> {
        let col = self.columns.get(idx)?;
        Some(match &col.source {
            SpecSource::User(uc) => Cow::Owned(crate::views::render_cell(obj, uc, now)),
            SpecSource::Server { .. } => Cow::Borrowed("<none>"),
            SpecSource::Curated(extract) => {
                let ctx = self.cell_context(obj, now);
                extract(&ctx)
            }
        })
    }

    /// Whether `header` is a user/printer column (typed sorting applies) as
    /// opposed to a curated one.
    pub fn is_user_column(&self, header: &str) -> bool {
        self.columns.iter().any(|c| {
            c.header == header
                && matches!(c.source, SpecSource::User(_) | SpecSource::Server { .. })
        })
    }

    /// Comparable value of `header`'s cell for `obj`, or `None` when the
    /// header isn't in this spec.
    pub fn sort_value(
        &self,
        obj: &DynamicObject,
        header: &str,
        now: i64,
    ) -> Option<crate::views::SortValue> {
        self.sort_value_with_table(obj, header, now, None)
    }

    pub fn sort_value_with_table(
        &self,
        obj: &DynamicObject,
        header: &str,
        now: i64,
        server: Option<&[serde_json::Value]>,
    ) -> Option<crate::views::SortValue> {
        let col = self.columns.iter().find(|c| c.header == header)?;
        Some(match &col.source {
            SpecSource::User(uc) => crate::views::sort_value(obj, uc, now),
            SpecSource::Server { index, column } => {
                column.sort_value(server.and_then(|cells| cells.get(*index)))
            }
            SpecSource::Curated(_) if let Some(resource) = col.usage => {
                crate::views::SortValue::Num(nodepool_used(&obj.data, resource))
            }
            SpecSource::Curated(extract) => {
                let ctx = self.cell_context(obj, now);
                let v = extract(&ctx);
                if is_numeric_header(&self.group, &self.plural, &col.original_header) {
                    crate::views::SortValue::Num(parse_leading_num(&v))
                } else {
                    crate::views::SortValue::Text(v.to_lowercase().to_string())
                }
            }
        })
    }

    pub fn server_column(&self, header: &str) -> Option<(usize, &crate::server_table::Column)> {
        match &self.columns.get(self.header_index(header)?)?.source {
            SpecSource::Server { index, column } => Some((*index, column)),
            _ => None,
        }
    }

    /// Configured fixed width for the column at `idx`, when it's a user
    /// column that set one.
    pub fn width_at(&self, idx: usize) -> Option<u16> {
        self.columns.get(idx)?.width
    }

    /// Configured alignment for the column at `idx`.
    pub fn align_at(&self, idx: usize) -> Option<crate::views::Align> {
        self.columns.get(idx)?.align
    }
}

/// Columns whose curated cell is a count/number and should sort numerically.
fn is_numeric_header(group: &str, plural: &str, header: &str) -> bool {
    // READY is a count ("1/2") for workloads, but flux kinds render it as
    // True/False/Unknown, which must sort as text.
    if header == "READY" {
        let cols = columns_for(group, plural);
        return ![
            FLUX_OBJECT_COLUMNS,
            FLUX_SOURCE_COLUMNS,
            FLUX_OPERATOR_COLUMNS,
            FLUX_INPUT_PROVIDER_COLUMNS,
            TERRAFORM_COLUMNS,
            NODEPOOL_COLUMNS,
            NODECLAIM_COLUMNS,
        ]
        .iter()
        .any(|flux| cols.as_ptr() == flux.as_ptr());
    }
    if header == "COUNT" && plural == "ns-resources" {
        return true;
    }
    // Inventory and input counts, named generically enough that only the
    // flux-operator kinds' own columns are known to hold numbers.
    if matches!(header, "RESOURCES" | "INPUTS") {
        return group == "fluxcd.controlplane.io";
    }
    if header == "NODES" {
        return group == "karpenter.sh";
    }
    matches!(
        header,
        "RESTARTS"
            | "DATA"
            | "ACTIVE"
            | "DESIRED"
            | "CURRENT"
            | "AVAILABLE"
            | "UP-TO-DATE"
            | "COMPLETIONS"
            | "ENDPOINTS"
    )
}

/// Parse the leading number of a cell (`"3"`, `"1/2"` → 1, `"<none>"` → 0).
pub(crate) fn parse_leading_num(s: &str) -> f64 {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let neg = bytes[i] == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit);
        if neg || bytes[i].is_ascii_digit() {
            let start = i;
            if neg {
                i += 1;
            }
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            return s[start..i]
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .unwrap_or(0.0);
        }
        i += 1;
    }
    0.0
}

/// Cells whose display value changes with wall time even when the Kubernetes
/// resourceVersion is unchanged. Table rendering can override cached values
/// with these without recomputing every curated column.
pub fn volatile_cell(obj: &DynamicObject, plural: &str, header: &str, now: i64) -> Option<String> {
    match (plural, header) {
        (_, "AGE") => Some(age(obj, now)),
        ("helm" | "helmhistory", "UPDATED") => Some(helm_updated(
            crate::helm::decode_summary(obj).and_then(|r| r.last_deployed_secs),
            now,
        )),
        ("events", "LAST-SEEN") => Some(event_last_seen(obj, now)),
        ("jobs", "DURATION") if sget(&obj.data, &["status", "completionTime"]).is_none() => {
            Some(job_duration(&obj.data, now))
        }
        ("cronjobs", "LAST-SCHEDULE") => {
            Some(time_since(&obj.data, &["status", "lastScheduleTime"], now))
        }
        _ => None,
    }
}

fn col_name<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(ctx.name)
}

fn col_age<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(ctx.age().to_string())
}

fn col_pod_ready<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(ctx.pod().0.clone())
}

fn col_pod_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(ctx.pod().1.clone())
}

fn col_pod_restarts<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(ctx.pod().2.clone())
}

fn col_pod_ip<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["status", "podIP"]).unwrap_or("<none>"))
}

fn col_pod_node<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "nodeName"]).unwrap_or("<none>"))
}

fn col_deploy_ready<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(format!(
        "{}/{}",
        iget(ctx.data, &["status", "readyReplicas"]),
        iopt(ctx.data, &["spec", "replicas"]).unwrap_or(1)
    ))
}

fn col_deploy_updated<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(iget(ctx.data, &["status", "updatedReplicas"]).to_string())
}

fn col_deploy_available<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(iget(ctx.data, &["status", "availableReplicas"]).to_string())
}

fn col_rs_desired<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(
        iopt(ctx.data, &["spec", "replicas"])
            .unwrap_or(1)
            .to_string(),
    )
}

fn col_rs_current<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(iget(ctx.data, &["status", "replicas"]).to_string())
}

fn col_rs_ready<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(iget(ctx.data, &["status", "readyReplicas"]).to_string())
}

fn col_sts_ready<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(format!(
        "{}/{}",
        iget(ctx.data, &["status", "readyReplicas"]),
        iopt(ctx.data, &["spec", "replicas"]).unwrap_or(1)
    ))
}

fn col_ds_desired<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(iget(ctx.data, &["status", "desiredNumberScheduled"]).to_string())
}

fn col_ds_current<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(iget(ctx.data, &["status", "currentNumberScheduled"]).to_string())
}

fn col_ds_ready<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(iget(ctx.data, &["status", "numberReady"]).to_string())
}

fn col_ds_available<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(iget(ctx.data, &["status", "numberAvailable"]).to_string())
}

fn col_deploy_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    if ctx.obj.metadata.deletion_timestamp.is_some() {
        return "Terminating".into();
    }
    Cow::Owned(workload_status(
        ctx.obj,
        WorkloadCounts::deployment(ctx.data),
    ))
}

fn col_sts_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    if ctx.obj.metadata.deletion_timestamp.is_some() {
        return "Terminating".into();
    }
    Cow::Owned(workload_status(
        ctx.obj,
        WorkloadCounts::statefulset(ctx.data),
    ))
}

fn col_rs_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    if ctx.obj.metadata.deletion_timestamp.is_some() {
        return "Terminating".into();
    }
    Cow::Owned(workload_status(
        ctx.obj,
        WorkloadCounts::replicaset(ctx.data),
    ))
}

fn col_ds_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    if ctx.obj.metadata.deletion_timestamp.is_some() {
        return "Terminating".into();
    }
    Cow::Owned(workload_status(
        ctx.obj,
        WorkloadCounts::daemonset(ctx.data),
    ))
}

/// The replica counts a workload's health is judged by, normalized across
/// the four controller shapes (Deployment/StatefulSet/ReplicaSet count
/// replicas; DaemonSet counts scheduled nodes).
struct WorkloadCounts {
    desired: i64,
    current: i64,
    ready: i64,
    /// Replicas that satisfy the update policy, including replicas retained
    /// by a StatefulSet partition or an OnDelete strategy.
    updated: i64,
}

impl WorkloadCounts {
    fn deployment(d: &Value) -> Self {
        WorkloadCounts {
            // spec.replicas defaults to 1 when unset.
            desired: iopt(d, &["spec", "replicas"]).unwrap_or(1),
            current: iget(d, &["status", "replicas"]),
            ready: iget(d, &["status", "readyReplicas"]),
            updated: iget(d, &["status", "updatedReplicas"]),
        }
    }

    fn statefulset(d: &Value) -> Self {
        let mut counts = Self::deployment(d);
        if sget(d, &["spec", "updateStrategy", "type"]) == Some("OnDelete") {
            counts.updated = counts.desired;
        } else {
            let partition = iget(d, &["spec", "updateStrategy", "rollingUpdate", "partition"]);
            counts.updated += partition.clamp(0, counts.desired.max(0));
        }
        counts
    }

    fn replicaset(d: &Value) -> Self {
        WorkloadCounts {
            desired: iopt(d, &["spec", "replicas"]).unwrap_or(1),
            current: iget(d, &["status", "replicas"]),
            ready: iget(d, &["status", "readyReplicas"]),
            // ReplicaSets manage a single template revision; every replica
            // they create is "updated" by definition.
            updated: iget(d, &["status", "replicas"]),
        }
    }

    fn daemonset(d: &Value) -> Self {
        WorkloadCounts {
            desired: iget(d, &["status", "desiredNumberScheduled"]),
            current: iget(d, &["status", "currentNumberScheduled"]),
            ready: iget(d, &["status", "numberReady"]),
            updated: if sget(d, &["spec", "updateStrategy", "type"]) == Some("OnDelete") {
                iget(d, &["status", "desiredNumberScheduled"])
            } else {
                iget(d, &["status", "updatedNumberScheduled"])
            },
        }
    }
}

/// Rollout-health summary for workload kinds, derived from the object's own
/// replica counts and conditions — the same evidence `X`/explain weighs, so
/// a red row here and an `X` verdict never disagree. The strings feed the
/// STATUS badge and the whole-row colorer (`theme::row_color`), which is how
/// an unhealthy deployment reads red like k9s instead of uniformly blue:
///
/// - `Ready` — every desired replica is ready (healthy blue row)
/// - `ScaledDown` — desired 0, nothing running (faded, like Completed)
/// - `Unavailable` — desired > 0 but zero ready, or Available=False (red)
/// - `Progressing` — a rollout/scale is actively replacing or creating
///   pods (peach, transitional)
/// - `Degraded` — fully rolled out yet pods aren't ready: crash loops,
///   failing probes, unschedulable (red)
/// - `Stalled` — the Progressing condition gave up
///   (ProgressDeadlineExceeded) or ReplicaFailure is set (red)
fn workload_status(obj: &DynamicObject, c: WorkloadCounts) -> String {
    let d = &obj.data;
    if let Some(generation) = obj.metadata.generation
        && iopt(d, &["status", "observedGeneration"]).unwrap_or(0) < generation
    {
        return "Progressing".into();
    }
    if c.desired == 0 {
        return if c.current == 0 {
            "ScaledDown".into()
        } else {
            // Scale-to-zero still tearing pods down.
            "Progressing".into()
        };
    }
    if condition_is(d, "ReplicaFailure", "True")
        || condition_reason(d, "Progressing") == Some("ProgressDeadlineExceeded")
    {
        return "Stalled".into();
    }
    if c.ready == 0 {
        return "Unavailable".into();
    }
    if c.updated < c.desired || c.current != c.desired {
        return "Progressing".into();
    }
    if condition_is(d, "Available", "False") {
        return "Unavailable".into();
    }
    if c.ready >= c.desired {
        return "Ready".into();
    }
    "Degraded".into()
}

/// Status of the condition with type `ty` equals `status`; a missing
/// condition never matches.
fn condition_is(d: &Value, ty: &str, status: &str) -> bool {
    condition(d, ty)
        .and_then(|c| c.get("status"))
        .and_then(Value::as_str)
        == Some(status)
}

fn condition_reason<'a>(d: &'a Value, ty: &str) -> Option<&'a str> {
    condition(d, ty)?.get("reason")?.as_str()
}

fn condition<'a>(d: &'a Value, ty: &str) -> Option<&'a Value> {
    d.pointer("/status/conditions")?
        .as_array()?
        .iter()
        .find(|c| c.get("type").and_then(Value::as_str) == Some(ty))
}

fn col_service_type<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(service_type(ctx.data))
}

fn col_service_cluster_ip<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "clusterIP"]).unwrap_or("<none>"))
}

fn col_service_external_ip<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(external_ip(ctx.data, service_type(ctx.data)))
}

fn col_service_ports<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(svc_ports(ctx.data))
}

fn col_node_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(node_status(ctx.data))
}

fn col_csr_signer<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "signerName"]).unwrap_or_default())
}

fn col_csr_requestor<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "username"]).unwrap_or_default())
}

fn col_csr_condition<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(csr_condition(ctx.data))
}

/// What `kubectl get csr` prints: the condition types in order, `Pending`
/// when there are none, and `,Issued` once the signer has set a certificate.
pub(crate) fn csr_condition(data: &Value) -> String {
    let mut types = csr_condition_types(data).collect::<Vec<_>>().join(",");
    if types.is_empty() {
        types.push_str("Pending");
    }
    if sget(data, &["status", "certificate"]).is_some_and(|c| !c.is_empty()) {
        types.push_str(",Issued");
    }
    types
}

pub(crate) fn csr_condition_types(data: &Value) -> impl Iterator<Item = &str> {
    data.pointer("/status/conditions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("type").and_then(Value::as_str))
}

fn col_node_roles<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(node_roles(ctx.obj, ctx.node_roles.as_deref()))
}

fn col_node_taints<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(count_arr(ctx.data, &["spec", "taints"]).to_string())
}

fn col_node_version<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["status", "nodeInfo", "kubeletVersion"]).unwrap_or_default())
}

fn col_node_internal_ip<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    node_addresses(ctx.data, "InternalIP")
}

fn col_node_external_ip<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    node_addresses(ctx.data, "ExternalIP")
}

fn node_addresses<'a>(data: &'a Value, address_type: &str) -> Cow<'a, str> {
    let addresses: Vec<&str> = array(data, "/status/addresses")
        .iter()
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some(address_type))
        .filter_map(|entry| entry.get("address").and_then(Value::as_str))
        .filter(|address| !address.trim().is_empty())
        .collect();
    match addresses.as_slice() {
        [] => Cow::Borrowed("<none>"),
        [address] => Cow::Borrowed(address),
        _ => Cow::Owned(addresses.join(",")),
    }
}

fn col_node_labels<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    let Some(labels) = ctx
        .obj
        .metadata
        .labels
        .as_ref()
        .filter(|labels| !labels.is_empty())
    else {
        return Cow::Borrowed("<none>");
    };
    Cow::Owned(
        labels
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(","),
    )
}

fn col_namespace_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["status", "phase"]).unwrap_or("Active"))
}

fn col_configmap_data<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned((count_obj(ctx.data, &["data"]) + count_obj(ctx.data, &["binaryData"])).to_string())
}

fn col_secret_type<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["type"]).unwrap_or("Opaque"))
}

fn col_secret_data<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(count_obj(ctx.data, &["data"]).to_string())
}

fn col_job_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    job_status(ctx.obj).into()
}

fn job_status(obj: &DynamicObject) -> &'static str {
    let d = &obj.data;
    if obj.metadata.deletion_timestamp.is_some() {
        "Terminating"
    } else if condition_is(d, "Failed", "True") || condition_is(d, "FailureTarget", "True") {
        "Failed"
    } else if condition_is(d, "Complete", "True") {
        "Completed"
    } else if condition_is(d, "SuccessCriteriaMet", "True") {
        "Completing"
    } else if d.pointer("/spec/suspend").and_then(Value::as_bool) == Some(true)
        || condition_is(d, "Suspended", "True")
    {
        "Suspended"
    } else if iget(d, &["status", "active"]) > 0 {
        "Running"
    } else {
        "Pending"
    }
}

/// Whether [`object_faulted`] judges this kind.
pub fn has_faults_rule(group: &str, plural: &str) -> bool {
    matches!(
        (group, plural),
        (
            "apps" | "extensions",
            "deployments" | "daemonsets" | "replicasets"
        ) | ("apps", "statefulsets")
            | ("batch", "jobs" | "cronjobs")
            | ("kustomize.toolkit.fluxcd.io", "kustomizations")
            | ("helm.toolkit.fluxcd.io", "helmreleases")
            | (
                "source.toolkit.fluxcd.io",
                "gitrepositories" | "helmrepositories" | "ocirepositories" | "buckets"
            )
            | (
                "fluxcd.controlplane.io",
                "resourcesets" | "fluxinstances" | "resourcesetinputproviders"
            )
            | ("infra.contrib.fluxcd.io", "terraforms")
            | ("argoproj.io", "applications" | "applicationsets")
            | ("" | "events.k8s.io", "events")
    )
}

/// Whether an object needs attention, for the `Ctrl+Z` faults filter:
/// a controller that is not fully ready, a Job that has not run cleanly,
/// a CronJob that is suspended or whose last run did not succeed, a Flux
/// object that is suspended or not `Ready`, an Argo CD Application or
/// ApplicationSet that is not healthy and synced, or an Event whose type is
/// not `Normal`. `None` for kinds the filter does not cover; pods have their
/// own rules.
pub fn object_faulted(group: &str, plural: &str, obj: &DynamicObject) -> Option<bool> {
    let d = &obj.data;
    let terminating = obj.metadata.deletion_timestamp.is_some();
    let counts = match (group, plural) {
        ("apps" | "extensions", "deployments") => WorkloadCounts::deployment(d),
        ("apps", "statefulsets") => WorkloadCounts::statefulset(d),
        ("apps" | "extensions", "daemonsets") => WorkloadCounts::daemonset(d),
        ("apps" | "extensions", "replicasets") => WorkloadCounts::replicaset(d),
        ("batch", "jobs") => {
            return Some(!matches!(
                job_status(obj),
                "Running" | "Completing" | "Completed"
            ));
        }
        ("batch", "cronjobs") => return Some(cronjob_faulted(obj)),
        ("kustomize.toolkit.fluxcd.io", _)
        | ("helm.toolkit.fluxcd.io", _)
        | ("source.toolkit.fluxcd.io", _)
        | ("infra.contrib.fluxcd.io", "terraforms") => {
            return Some(
                terminating || bget(d, &["spec", "suspend"]) || ready_condition(d).0 != "True",
            );
        }
        ("fluxcd.controlplane.io", _) => {
            return Some(
                terminating || flux_operator_disabled(obj) || ready_condition(d).0 != "True",
            );
        }
        ("argoproj.io", "applications") => {
            return Some(
                terminating
                    || sget(d, &["status", "health", "status"]) != Some("Healthy")
                    || sget(d, &["status", "sync", "status"]) != Some("Synced"),
            );
        }
        ("argoproj.io", "applicationsets") => {
            return Some(terminating || crate::argocd::applicationset_status(obj) != "Synced");
        }
        ("" | "events.k8s.io", "events") => return Some(sget(d, &["type"]) != Some("Normal")),
        _ => return None,
    };
    Some(
        terminating
            || !matches!(
                workload_status(obj, counts).as_str(),
                "Ready" | "ScaledDown"
            ),
    )
}

/// A CronJob is faulted when it is suspended, terminating, or its last
/// scheduled run finished without succeeding. A run still active is not
/// judged yet.
fn cronjob_faulted(obj: &DynamicObject) -> bool {
    matches!(cronjob_status(obj), "Terminating" | "Suspended" | "Failed")
}

/// The last scheduled run finished without a success after it.
fn cronjob_last_run_failed(d: &Value) -> bool {
    match (
        timestamp_secs(d, &["status", "lastScheduleTime"]),
        timestamp_secs(d, &["status", "lastSuccessfulTime"]),
    ) {
        (Some(scheduled), Some(succeeded)) => succeeded < scheduled,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn col_job_completions<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(format!(
        "{}/{}",
        iget(ctx.data, &["status", "succeeded"]),
        iget(ctx.data, &["spec", "completions"]).max(1)
    ))
}

fn col_job_duration<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(job_duration(ctx.data, ctx.now))
}

fn workload_kind(obj: &DynamicObject) -> &str {
    obj.types.as_ref().map_or("", |t| t.kind.as_str())
}

fn ns_resource_field<'a>(ctx: &CellContext<'a>, field: &str) -> Cow<'a, str> {
    Cow::Borrowed(ctx.data[field].as_str().unwrap_or(""))
}

fn col_ns_resource_kind<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    ns_resource_field(ctx, "kind")
}

fn col_ns_resource_group<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    ns_resource_field(ctx, "group")
}

fn col_ns_resource_count<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    ns_resource_field(ctx, "count")
}

fn col_api_resource_aliases<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    ns_resource_field(ctx, "aliases")
}

fn col_api_resource_api_version<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    ns_resource_field(ctx, "apiVersion")
}

fn col_api_resource_scope<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    ns_resource_field(ctx, "scope")
}

fn col_api_resource_kind<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    ns_resource_field(ctx, "kind")
}

fn col_api_resource_scalable<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(if ctx.data["scalable"].as_bool().unwrap_or(false) {
        "true"
    } else {
        "false"
    })
}

fn col_workload_kind<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(workload_kind(ctx.obj))
}

fn col_workload_ready<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    let d = ctx.data;
    match workload_kind(ctx.obj) {
        "Pod" => Cow::Owned(ctx.pod().0.clone()),
        "Deployment" | "StatefulSet" => col_deploy_ready(ctx),
        "DaemonSet" => Cow::Owned(format!(
            "{}/{}",
            iget(d, &["status", "numberReady"]),
            iget(d, &["status", "desiredNumberScheduled"])
        )),
        "Job" => col_job_completions(ctx),
        _ => Cow::Borrowed(""),
    }
}

fn col_workload_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    match workload_kind(ctx.obj) {
        "Pod" => Cow::Owned(ctx.pod().1.clone()),
        "Deployment" => col_deploy_status(ctx),
        "StatefulSet" => col_sts_status(ctx),
        "DaemonSet" => col_ds_status(ctx),
        "Job" => col_job_status(ctx),
        "CronJob" => Cow::Borrowed(cronjob_status(ctx.obj)),
        _ => Cow::Borrowed(""),
    }
}

fn col_cronjob_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(cronjob_status(ctx.obj))
}

/// A CronJob's state, from the same evidence as its faults rule, so a row
/// the faults filter keeps is never tinted healthy.
fn cronjob_status(obj: &DynamicObject) -> &'static str {
    let d = &obj.data;
    if obj.metadata.deletion_timestamp.is_some() {
        "Terminating"
    } else if bget(d, &["spec", "suspend"]) {
        "Suspended"
    } else if count_arr(d, &["status", "active"]) > 0 {
        "Running"
    } else if cronjob_last_run_failed(d) {
        "Failed"
    } else {
        "Scheduled"
    }
}

fn col_cronjob_schedule<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "schedule"]).unwrap_or_default())
}

fn col_cronjob_suspend<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(bget(ctx.data, &["spec", "suspend"]).to_string())
}

fn col_cronjob_active<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(count_arr(ctx.data, &["status", "active"]).to_string())
}

fn col_cronjob_last_schedule<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(time_since(
        ctx.data,
        &["status", "lastScheduleTime"],
        ctx.now,
    ))
}

fn col_event_type<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["type"]).unwrap_or_default())
}

fn col_event_reason<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["reason"]).unwrap_or_default())
}

fn col_event_object<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    event_object(ctx.data)
}

fn col_event_message<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    event_message(ctx.data)
}

fn col_event_last_seen<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(event_last_seen(ctx.obj, ctx.now))
}

fn col_event_count<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(event_count(ctx.data).to_string())
}

fn col_hpa_reference<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    hpa_reference(ctx.data)
}

fn col_hpa_targets<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(hpa_targets(ctx.data))
}

fn col_hpa_minpods<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(
        iopt(ctx.data, &["spec", "minReplicas"])
            .unwrap_or(1)
            .to_string(),
    )
}

fn col_hpa_maxpods<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(
        iopt(ctx.data, &["spec", "maxReplicas"])
            .map(|n| n.to_string())
            .unwrap_or_default(),
    )
}

fn col_hpa_replicas<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(
        iopt(ctx.data, &["status", "currentReplicas"])
            .unwrap_or(0)
            .to_string(),
    )
}

fn col_pvc_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    if ctx.obj.metadata.deletion_timestamp.is_some() {
        return "Terminating".into();
    }
    Cow::Borrowed(sget(ctx.data, &["status", "phase"]).unwrap_or_default())
}

fn col_pvc_volume<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "volumeName"]).unwrap_or_default())
}

fn col_pvc_capacity<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["status", "capacity", "storage"]).unwrap_or_default())
}

fn col_pv_capacity<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "capacity", "storage"]).unwrap_or_default())
}

fn col_pv_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    if ctx.obj.metadata.deletion_timestamp.is_some() {
        return "Terminating".into();
    }
    Cow::Borrowed(sget(ctx.data, &["status", "phase"]).unwrap_or_default())
}

fn col_pv_claim<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "claimRef", "name"]).unwrap_or_default())
}

fn col_ingress_class<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "ingressClassName"]).unwrap_or("<none>"))
}

fn col_ingress_hosts<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(ingress_hosts(ctx.data))
}

fn col_ingress_address<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(ingress_address(ctx.data))
}

fn col_httproute_hostnames<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(httproute_hostnames(ctx.data))
}

fn col_httproute_routes<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(httproute_routes(ctx.data))
}

fn col_endpoint_count<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    count_endpoints(ctx.data)
}

fn col_crd_group<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "group"]).unwrap_or_default())
}

fn col_crd_kind<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "names", "kind"]).unwrap_or_default())
}

fn col_crd_versions<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(crd_versions(ctx.data))
}

fn col_crd_scope<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["spec", "scope"]).unwrap_or_default())
}

fn col_flux_ready<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(ready_condition(ctx.data).0)
}

fn col_flux_message<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(ready_condition(ctx.data).1)
}

fn col_flux_revision<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(flux_revision(ctx.data))
}

fn col_flux_source_revision<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(flux_source_revision(ctx.data))
}

fn col_flux_source_url<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    flux_source_url(ctx.data)
}

fn col_flux_suspended<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(bget(ctx.data, &["spec", "suspend"]).to_string())
}

/// Only the revision tofu-controller applied: a planned revision waiting for
/// approval is not applied yet.
fn col_terraform_revision<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["status", "lastAppliedRevision"]).unwrap_or_default())
}

/// The pending plan id, which `spec.approvePlan` takes, marked when the plan
/// destroys.
fn col_terraform_plan<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    match sget(ctx.data, &["status", "plan", "pending"]).filter(|p| !p.is_empty()) {
        Some(pending) if bget(ctx.data, &["status", "plan", "isDestroyPlan"]) => {
            Cow::Owned(format!("{pending} (destroy)"))
        }
        Some(pending) => Cow::Borrowed(pending),
        None => Cow::Borrowed(""),
    }
}

fn col_flux_inventory<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(count_arr(ctx.data, &["status", "inventory", "entries"]).to_string())
}

fn col_flux_exported_revision<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["status", "lastExportedRevision"]).unwrap_or_default())
}

fn col_flux_exported_inputs<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(count_arr(ctx.data, &["status", "exportedInputs"]).to_string())
}

fn col_nodepool_nodeclass<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(
        sget(
            ctx.data,
            &["spec", "template", "spec", "nodeClassRef", "name"],
        )
        .unwrap_or_default(),
    )
}

/// `status.nodes` from Karpenter v1.8 on, else the `nodes` entry Karpenter
/// has kept among the pool's `status.resources` since v1.0.
fn col_nodepool_nodes<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    let nodes = iopt(ctx.data, &["status", "nodes"]).or_else(|| {
        ctx.data
            .pointer("/status/resources/nodes")
            .and_then(Value::as_str)
            .and_then(crate::views::parse_quantity)
            .map(|n| n as i64)
    });
    Cow::Owned(nodes.unwrap_or(0).to_string())
}

fn col_nodepool_cpu<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(nodepool_usage(ctx.data, "cpu", |v| {
        fmt_cpu((v * 1000.0).round() as i64)
    }))
}

fn col_nodepool_memory<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(nodepool_usage(ctx.data, "memory", |v| {
        fmt_mem(v.ceil() as i64)
    }))
}

/// What a pool holds of `resource` against its `spec.limits`:
/// `used/limit (N%)`, or the used amount alone when the pool has no limit
/// for it — a percentage of nothing would read as an empty pool. The
/// percentage is floored, so `100%` means the limit is reached.
fn nodepool_usage(d: &Value, resource: &str, fmt: fn(f64) -> String) -> String {
    let used = nodepool_used(d, resource);
    let shown = |v: f64| {
        let s = fmt(v);
        if s == "-" { "0".to_string() } else { s }
    };
    match nodepool_quantity(d, &format!("/spec/limits/{resource}")) {
        Some(limit) => {
            let pct = if limit > 0.0 {
                (used / limit * 100.0).floor() as i64
            } else {
                100
            };
            format!("{}/{} ({pct}%)", shown(used), shown(limit))
        }
        None => shown(used),
    }
}

/// How much of `resource` a pool holds, from `status.resources`, before any
/// rounding for display: the cell and its sort key both start here.
fn nodepool_used(d: &Value, resource: &str) -> f64 {
    nodepool_quantity(d, &format!("/status/resources/{resource}")).unwrap_or(0.0)
}

fn nodepool_quantity(d: &Value, path: &str) -> Option<f64> {
    d.pointer(path)
        .and_then(|v| match v {
            Value::String(s) => crate::views::parse_quantity(s),
            Value::Number(n) => n.as_f64(),
            _ => None,
        })
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// The utilization percentage a `used/limit (N%)` cell carries, if the pool
/// has a limit.
pub fn usage_percent(cell: &str) -> Option<i64> {
    let start = cell.rfind('(')? + 1;
    let end = start + cell[start..].find("%)")?;
    cell[start..end].parse().ok()
}

/// The disruption budgets of a pool: how many nodes each allows to be
/// disrupted at once, with any schedule or reasons it is limited to.
fn col_nodepool_budget<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    let Some(budgets) = ctx
        .data
        .pointer("/spec/disruption/budgets")
        .and_then(Value::as_array)
    else {
        return Cow::Borrowed("");
    };
    let parts: Vec<String> = budgets
        .iter()
        .filter_map(|b| {
            let nodes = b.get("nodes").and_then(Value::as_str)?;
            let mut part = nodes.to_string();
            if let Some(reasons) = b.get("reasons").and_then(Value::as_array) {
                let reasons: Vec<&str> = reasons.iter().filter_map(Value::as_str).collect();
                if !reasons.is_empty() {
                    part.push_str(&format!(" {}", reasons.join("+")));
                }
            }
            if let Some(schedule) = b.get("schedule").and_then(Value::as_str) {
                let duration = b.get("duration").and_then(Value::as_str).unwrap_or("?");
                part.push_str(&format!(" @{schedule} for {duration}"));
            }
            Some(part)
        })
        .collect();
    Cow::Owned(parts.join(", "))
}

fn label<'a>(obj: &'a DynamicObject, key: &str) -> &'a str {
    obj.metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(key))
        .map(String::as_str)
        .unwrap_or_default()
}

fn col_nodeclaim_pool<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(label(ctx.obj, "karpenter.sh/nodepool"))
}

fn col_nodeclaim_instance<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(label(ctx.obj, "node.kubernetes.io/instance-type"))
}

fn col_nodeclaim_capacity<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(label(ctx.obj, "karpenter.sh/capacity-type"))
}

fn col_nodeclaim_zone<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(label(ctx.obj, "topology.kubernetes.io/zone"))
}

fn col_nodeclaim_node<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["status", "nodeName"]).unwrap_or_default())
}

fn col_nodeclaim_drifted<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(condition_flag(ctx.data, "Drifted"))
}

fn col_nodeclaim_consolidatable<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(condition_flag(ctx.data, "Consolidatable"))
}

/// A condition Karpenter only sets while it holds: its status when present,
/// `False` when Karpenter has cleared it.
fn condition_flag<'a>(d: &'a Value, ty: &str) -> &'a str {
    condition(d, ty)
        .and_then(|c| c.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("False")
}

/// flux-operator kinds pause through `fluxcd.controlplane.io/reconcile:
/// disabled` rather than `spec.suspend`.
fn col_flux_operator_suspended<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(flux_operator_disabled(ctx.obj).to_string())
}

fn flux_operator_disabled(obj: &DynamicObject) -> bool {
    obj.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get("fluxcd.controlplane.io/reconcile"))
        .is_some_and(|v| v == "disabled")
}

fn col_argocd_sync<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(crate::argocd::sync_cell(ctx.obj))
}

fn col_argocd_health<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(sget(ctx.data, &["status", "health", "status"]).unwrap_or_default())
}

fn col_argocd_revision<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    // Shares `argocd::revision` with the view: the fields it reads grew a
    // multi-source form, and a second copy here missed it.
    let rev = crate::argocd::revision(ctx.obj);
    // Full commit SHAs are abbreviated; chart versions and branch names are not
    // SHAs and must stay readable.
    if rev.len() >= 40 && rev.chars().all(|c| c.is_ascii_hexdigit()) {
        Cow::Borrowed(&rev[..7])
    } else {
        Cow::Borrowed(rev)
    }
}

/// Three states, not a boolean: an Application with no `automated` block is
/// normally configured for manual syncs, and only reads as suspended when
/// sofka is the one holding its original policy.
fn col_argocd_auto_sync<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(crate::argocd::auto_sync(ctx.obj).label())
}

fn col_argocd_appset_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(crate::argocd::applicationset_status(ctx.obj))
}

fn col_argocd_appset_generators<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(crate::argocd::generators(ctx.obj).join(", "))
}

/// `status.resources[]` holds one entry per Application the generators
/// produced; counting it directly avoids relying on `status.resourcesCount`,
/// which older Argo CD versions don't write.
fn col_argocd_appset_apps<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    let n = ctx
        .data
        .pointer("/status/resources")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    Cow::Owned(n.to_string())
}

// A Helm release row's underlying object is the raw storage `Secret`
// (`ctx.name`/`ctx.obj` are the ugly `sh.helm.release.v1.<release>.v<n>`
// name), never the release itself — every cell here goes through
// `crate::helm` instead of `ctx.name`/`ctx.data`.

fn col_helm_name<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(crate::helm::release_name(ctx.obj).unwrap_or(ctx.name))
}

fn col_helm_revision<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(
        crate::helm::revision(ctx.obj)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
    )
}

fn col_rollout_revision<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(
        crate::rollout::revision(ctx.obj)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
    )
}

/// A placeholder: the real value depends on the other revisions, so the app
/// fills it in when it renders the row.
fn col_rollout_status<'a>(_ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed("superseded")
}

fn col_rollout_images<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(crate::rollout::images(ctx.obj))
}

fn col_rollout_change_cause<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Borrowed(crate::rollout::change_cause(ctx.obj))
}

fn col_helm_status<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(
        ctx.helm()
            .map(|r| r.status.clone())
            .unwrap_or_else(|| "<invalid>".into()),
    )
}

fn col_helm_chart<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(match ctx.helm() {
        Some(r) if !r.chart_name.is_empty() => format!("{}-{}", r.chart_name, r.chart_version),
        _ => "<unknown>".into(),
    })
}

fn col_helm_app_version<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(
        ctx.helm()
            .map(|r| r.app_version.clone())
            .unwrap_or_default(),
    )
}

fn col_helm_description<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(
        ctx.helm()
            .map(|r| r.description.clone())
            .unwrap_or_default(),
    )
}

fn col_helm_updated<'a>(ctx: &CellContext<'a>) -> Cow<'a, str> {
    Cow::Owned(helm_updated(
        ctx.helm().and_then(|r| r.last_deployed_secs),
        ctx.now,
    ))
}

fn helm_updated(deployed: Option<i64>, now: i64) -> String {
    match deployed {
        Some(secs) => humanize(now.saturating_sub(secs).max(0)),
        None => "<unknown>".into(),
    }
}

// ----- helpers ------------------------------------------------------------

fn service_type(d: &Value) -> &str {
    sget(d, &["spec", "type"]).unwrap_or("ClusterIP")
}

/// Comma-joined CRD version names (`spec.versions[].name`), e.g. `v1,v1beta1`.
fn crd_versions(d: &Value) -> String {
    let names: Vec<&str> = d
        .pointer("/spec/versions")
        .and_then(Value::as_array)
        .map(|vs| {
            vs.iter()
                .filter_map(|v| v.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        "<none>".into()
    } else {
        names.join(",")
    }
}

/// (status, message) of the `Ready` condition, the health summary Flux (and
/// most condition-based CRDs) maintain. Missing condition reads as Unknown —
/// e.g. a Kustomization the controller hasn't reconciled yet.
fn ready_condition(d: &Value) -> (&str, &str) {
    d.pointer("/status/conditions")
        .and_then(Value::as_array)
        .and_then(|conds| {
            conds
                .iter()
                .find(|c| c.get("type").and_then(Value::as_str) == Some("Ready"))
        })
        .map(|c| {
            (
                c.get("status").and_then(Value::as_str).unwrap_or("Unknown"),
                c.get("message").and_then(Value::as_str).unwrap_or_default(),
            )
        })
        .unwrap_or(("Unknown", ""))
}

/// Last applied revision of a Flux object: Kustomizations (and HelmRelease
/// v2beta*) expose `lastAppliedRevision`; HelmRelease v2 GA moved it into
/// `history`, with `lastAttemptedRevision` as the pre-first-success fallback.
fn flux_revision(d: &Value) -> &str {
    sget(d, &["status", "lastAppliedRevision"])
        .or_else(|| {
            d.pointer("/status/history/0/chartVersion")
                .and_then(Value::as_str)
        })
        .or_else(|| sget(d, &["status", "lastAttemptedRevision"]))
        .unwrap_or_default()
}

fn flux_source_revision(d: &Value) -> &str {
    sget(d, &["status", "artifact", "revision"])
        .or_else(|| sget(d, &["status", "lastAppliedRevision"]))
        .or_else(|| sget(d, &["status", "lastAttemptedRevision"]))
        .unwrap_or_default()
}

fn flux_source_url(d: &Value) -> Cow<'_, str> {
    if let Some(url) = sget(d, &["spec", "url"]) {
        return Cow::Borrowed(url);
    }
    let endpoint = sget(d, &["spec", "endpoint"]);
    let bucket = sget(d, &["spec", "bucketName"]);
    match (endpoint, bucket) {
        (Some(endpoint), Some(bucket)) => {
            Cow::Owned(format!("{}/{}", endpoint.trim_end_matches('/'), bucket))
        }
        (Some(endpoint), None) => Cow::Borrowed(endpoint),
        (None, Some(bucket)) => Cow::Borrowed(bucket),
        (None, None) => Cow::Borrowed(""),
    }
}

fn sget<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for p in path {
        cur = cur.get(p)?;
    }
    cur.as_str()
}

fn iopt(v: &Value, path: &[&str]) -> Option<i64> {
    let mut cur = v;
    for p in path {
        cur = cur.get(p)?;
    }
    cur.as_i64()
}

fn iget(v: &Value, path: &[&str]) -> i64 {
    let mut cur = v;
    for p in path {
        match cur.get(p) {
            Some(n) => cur = n,
            None => return 0,
        }
    }
    cur.as_i64().unwrap_or(0)
}

fn bget(v: &Value, path: &[&str]) -> bool {
    let mut cur = v;
    for p in path {
        match cur.get(p) {
            Some(n) => cur = n,
            None => return false,
        }
    }
    cur.as_bool().unwrap_or(false)
}

fn count_obj(v: &Value, path: &[&str]) -> usize {
    let mut cur = v;
    for p in path {
        match cur.get(p) {
            Some(n) => cur = n,
            None => return 0,
        }
    }
    cur.as_object().map(|o| o.len()).unwrap_or(0)
}

fn count_arr(v: &Value, path: &[&str]) -> usize {
    let mut cur = v;
    for p in path {
        match cur.get(p) {
            Some(n) => cur = n,
            None => return 0,
        }
    }
    cur.as_array().map(|a| a.len()).unwrap_or(0)
}

/// Compact human age, e.g. `3d4h`, `12m`, `45s`.
pub fn age(obj: &DynamicObject, now: i64) -> String {
    match age_secs(obj, now) {
        Some(secs) => humanize(secs),
        None => "<unknown>".into(),
    }
}

/// Age in seconds since creation, or `None` if the object has no timestamp.
/// Used both for the AGE column and for sorting by age.
pub fn age_secs(obj: &DynamicObject, now: i64) -> Option<i64> {
    let ts = obj.metadata.creation_timestamp.as_ref()?;
    Some((now - ts.0.as_second()).max(0))
}

/// Last event occurrence, with creation time as the fallback.
pub fn event_last_seen_secs(obj: &DynamicObject) -> Option<i64> {
    [
        "/series/lastObservedTime",
        "/lastTimestamp",
        "/deprecatedLastTimestamp",
        "/eventTime",
        "/firstTimestamp",
        "/deprecatedFirstTimestamp",
    ]
    .iter()
    .find_map(|path| {
        obj.data
            .pointer(path)?
            .as_str()?
            .parse::<Timestamp>()
            .ok()
            .map(|ts| ts.as_second())
    })
    .or_else(|| {
        obj.metadata
            .creation_timestamp
            .as_ref()
            .map(|ts| ts.0.as_second())
    })
}

fn event_last_seen(obj: &DynamicObject, now: i64) -> String {
    event_last_seen_secs(obj)
        .map(|secs| humanize((now - secs).max(0)))
        .unwrap_or_else(|| "<unknown>".into())
}

/// One reading of the wall clock, in epoch seconds, for a whole frame or
/// rebuild. Every elapsed-time cell and sort key derives from a single call so
/// a frame is internally consistent — and so a 2,000-row table takes one
/// syscall instead of one per visible time cell.
pub fn now_secs() -> i64 {
    Timestamp::now().as_second()
}

fn timestamp_secs(d: &Value, path: &[&str]) -> Option<i64> {
    sget(d, path)
        .and_then(|s| s.parse::<Timestamp>().ok())
        .map(|ts| ts.as_second())
}

/// Epoch seconds of a CronJob's `status.lastScheduleTime` — the sortable
/// value behind the humanized LAST-SCHEDULE cell.
pub fn last_schedule_secs(obj: &DynamicObject) -> Option<i64> {
    timestamp_secs(&obj.data, &["status", "lastScheduleTime"])
}

/// Elapsed seconds behind a Job's humanized DURATION cell (running jobs
/// measure against now).
pub fn job_duration_secs(obj: &DynamicObject, now: i64) -> Option<i64> {
    let start = timestamp_secs(&obj.data, &["status", "startTime"])?;
    let end = timestamp_secs(&obj.data, &["status", "completionTime"]).unwrap_or(now);
    Some((end - start).max(0))
}

fn time_since(d: &Value, path: &[&str], now: i64) -> String {
    timestamp_secs(d, path)
        .map(|secs| humanize((now - secs).max(0)))
        .unwrap_or_else(|| "<none>".into())
}

fn job_duration(d: &Value, now: i64) -> String {
    let Some(start) = timestamp_secs(d, &["status", "startTime"]) else {
        return "<none>".into();
    };
    let end = timestamp_secs(d, &["status", "completionTime"]).unwrap_or(now);
    humanize((end - start).max(0))
}

/// Compact duration, e.g. `3d4h`, `12m`, `45s`.
pub(crate) fn humanize(secs: i64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if d > 0 {
        if h > 0 && d < 7 {
            format!("{d}d{h}h")
        } else {
            format!("{d}d")
        }
    } else if h > 0 {
        if m > 0 {
            format!("{h}h{m}m")
        } else {
            format!("{h}h")
        }
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{s}s")
    }
}

/// The array at `ptr`, or empty when the object does not carry it.
fn array<'a>(d: &'a Value, ptr: &str) -> &'a [Value] {
    d.pointer(ptr).and_then(Value::as_array).map_or(&[], |a| a)
}

/// Restartable init containers — native sidecars — from a pod spec. They run
/// alongside the app containers for the pod's whole life instead of finishing
/// before it starts, so they count as containers everywhere kubectl counts.
fn sidecars(d: &Value) -> impl Iterator<Item = &Value> {
    array(d, "/spec/initContainers")
        .iter()
        .filter(|c| c.get("restartPolicy").and_then(Value::as_str) == Some("Always"))
}

/// (ready "n/m", status, restarts) for a pod, approximating kubectl logic.
fn pod_summary(obj: &DynamicObject) -> (String, String, String) {
    let d = &obj.data;
    let statuses = array(d, "/status/containerStatuses");

    // The denominator comes from the spec, like kubectl's. A kubelet is what
    // publishes `containerStatuses`, so a pod that never reached one — never
    // scheduled, or scheduled a moment ago — carries none and would read
    // `0/0` where kubectl reads `0/1`. A spec always has containers, so an
    // empty one means a truncated object, not a pod of nothing: there, fall
    // back to whatever did report.
    let total = (array(d, "/spec/containers").len() + sidecars(d).count()).max(statuses.len());

    let sidecar_statuses = array(d, "/status/initContainerStatuses")
        .iter()
        .filter(|s| sidecars(d).any(|c| c.get("name") == s.get("name")));

    let mut ready = 0usize;
    for c in statuses.iter().chain(sidecar_statuses) {
        if c.get("ready").and_then(Value::as_bool).unwrap_or(false) {
            ready += 1;
        }
    }

    (
        format!("{ready}/{total}"),
        pod_status(obj),
        pod_restarts(obj).to_string(),
    )
}

/// Restarts shown in the pod row. Normal init restarts apply only while the
/// pod initializes; native sidecars continue to count after initialization.
pub(crate) fn pod_restarts(obj: &DynamicObject) -> i64 {
    let d = &obj.data;
    let initializing = !pod_initialized(obj) && pod_init_status(obj).is_some();
    array(d, "/status/containerStatuses")
        .iter()
        .chain(
            array(d, "/status/initContainerStatuses")
                .iter()
                .filter(|s| initializing || sidecars(d).any(|c| c.get("name") == s.get("name"))),
        )
        .filter_map(|c| c.get("restartCount").and_then(Value::as_i64))
        .sum()
}

fn pod_initialized(obj: &DynamicObject) -> bool {
    array(&obj.data, "/status/conditions").iter().any(|c| {
        c.get("type").and_then(Value::as_str) == Some("Initialized")
            && c.get("status").and_then(Value::as_str) == Some("True")
    })
}

/// Init state can still report a sidecar failure after the pod initializes.
fn pod_init_status(obj: &DynamicObject) -> Option<String> {
    let d = &obj.data;
    let init = array(d, "/spec/initContainers");
    let statuses = array(d, "/status/initContainerStatuses");
    for (i, container) in init.iter().enumerate() {
        let Some(status) = statuses
            .iter()
            .find(|s| s.get("name") == container.get("name"))
        else {
            // Before the kubelet reports init state, keep the Pod reason or
            // scheduling condition instead of inventing init progress.
            continue;
        };
        if status
            .pointer("/state/terminated/exitCode")
            .and_then(Value::as_i64)
            == Some(0)
        {
            continue;
        }
        let sidecar = container.get("restartPolicy").and_then(Value::as_str) == Some("Always");
        if sidecar
            && (status.get("started").and_then(Value::as_bool) == Some(true)
                || (status.get("started").is_none() && status.pointer("/state/running").is_some()))
        {
            continue;
        }
        if let Some(terminated) = status.pointer("/state/terminated") {
            return Some(format!("Init:{}", termination_reason(terminated)));
        }
        if let Some(reason) = status
            .pointer("/state/waiting/reason")
            .and_then(Value::as_str)
            && !reason.is_empty()
            && reason != "PodInitializing"
        {
            return Some(format!("Init:{reason}"));
        }
        return Some(format!("Init:{i}/{}", init.len()));
    }
    None
}

fn termination_reason(terminated: &Value) -> String {
    if let Some(reason) = terminated
        .get("reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return reason.to_string();
    }
    let signal = terminated
        .get("signal")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if signal != 0 {
        format!("Signal:{signal}")
    } else {
        format!(
            "ExitCode:{}",
            terminated
                .get("exitCode")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        )
    }
}

/// A pod's STATUS cell, including initialization and specific failure reasons.
pub fn pod_status(obj: &DynamicObject) -> String {
    let d = &obj.data;
    if obj.metadata.deletion_timestamp.is_some() {
        return "Terminating".to_string();
    }
    let init_status = match pod_init_status(obj) {
        Some(status) if !pod_initialized(obj) => return status,
        status => status,
    };
    let statuses = array(d, "/status/containerStatuses");

    let mut waiting_reason: Option<String> = None;
    let mut terminated_reason: Option<String> = None;
    let mut completed = false;
    for c in statuses {
        if let Some(r) = c.pointer("/state/waiting/reason").and_then(Value::as_str)
            && !r.is_empty()
            && (r != "ContainerCreating" || waiting_reason.is_none())
        {
            waiting_reason = Some(r.to_string());
        }
        if let Some(terminated) = c.pointer("/state/terminated") {
            let reason = termination_reason(terminated);
            if reason == "Completed" {
                completed = true;
            } else {
                terminated_reason = Some(reason);
            }
        }
    }

    if let Some(r) = waiting_reason {
        r
    } else if let Some(r) = terminated_reason {
        r
    } else if let Some(status) = init_status.filter(|_| !completed) {
        status
    } else if array(d, "/status/conditions").iter().any(|c| {
        c.get("type").and_then(Value::as_str) == Some("PodScheduled")
            && c.get("reason").and_then(Value::as_str) == Some("SchedulingGated")
    }) {
        "SchedulingGated".to_string()
    } else {
        sget(d, &["status", "reason"])
            .filter(|r| !r.is_empty())
            .or_else(|| sget(d, &["status", "phase"]))
            .unwrap_or("Unknown")
            .to_string()
    }
}

fn external_ip(d: &Value, typ: &str) -> String {
    if typ == "ExternalName" {
        return sget(d, &["spec", "externalName"])
            .unwrap_or("<none>")
            .to_string();
    }
    let mut ips = Vec::new();
    if typ == "LoadBalancer"
        && let Some(ingress) = d
            .pointer("/status/loadBalancer/ingress")
            .and_then(Value::as_array)
    {
        for address in ingress {
            if let Some(value) = address
                .get("ip")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    address
                        .get("hostname")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                && !ips.contains(&value)
            {
                ips.push(value);
            }
        }
    }
    if let Some(external) = d.pointer("/spec/externalIPs").and_then(Value::as_array) {
        for address in external
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if !ips.contains(&address) {
                ips.push(address);
            }
        }
    }
    if !ips.is_empty() {
        ips.join(",")
    } else if typ == "LoadBalancer" {
        "<pending>".into()
    } else {
        "<none>".into()
    }
}

fn svc_ports(d: &Value) -> String {
    d.pointer("/spec/ports")
        .and_then(Value::as_array)
        .map(|ports| {
            ports
                .iter()
                .map(|p| {
                    let port = p.get("port").and_then(Value::as_i64).unwrap_or(0);
                    let proto = p.get("protocol").and_then(Value::as_str).unwrap_or("TCP");
                    match p.get("nodePort").and_then(Value::as_i64).filter(|p| *p > 0) {
                        Some(node_port) => format!("{port}:{node_port}/{proto}"),
                        None => format!("{port}/{proto}"),
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|ports| !ports.is_empty())
        .unwrap_or_else(|| "<none>".into())
}

fn node_status(d: &Value) -> &'static str {
    let ready = d
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .and_then(|conds| {
            conds
                .iter()
                .find(|c| c.get("type").and_then(Value::as_str) == Some("Ready"))
        })
        .map(|c| {
            if c.get("status").and_then(Value::as_str) == Some("True") {
                "Ready"
            } else {
                "NotReady"
            }
        })
        .unwrap_or("Unknown");

    if d.pointer("/spec/unschedulable").and_then(Value::as_bool) == Some(true) {
        match ready {
            "Ready" => "Ready,SchedulingDisabled",
            "NotReady" => "NotReady,SchedulingDisabled",
            _ => "Unknown,SchedulingDisabled",
        }
    } else {
        ready
    }
}

fn node_roles(obj: &DynamicObject, sources: Option<&crate::config::NodeRoles>) -> String {
    let mut roles = Vec::new();
    if let Some(labels) = &obj.metadata.labels {
        let prefixes = std::iter::once("node-role.kubernetes.io/").chain(
            sources
                .into_iter()
                .flat_map(|s| s.label_prefixes.iter().map(String::as_str)),
        );
        for prefix in prefixes.filter(|prefix| !prefix.is_empty()) {
            roles.extend(
                labels
                    .keys()
                    .filter_map(|key| key.strip_prefix(prefix))
                    .filter(|role| !role.is_empty()),
            );
        }
        let keys = std::iter::once("kubernetes.io/role").chain(
            sources
                .into_iter()
                .flat_map(|s| s.label_keys.iter().map(String::as_str)),
        );
        roles.extend(
            keys.filter_map(|key| labels.get(key))
                .filter(|role| !role.is_empty())
                .map(String::as_str),
        );
    }
    roles.sort_unstable();
    roles.dedup();
    if roles.is_empty() {
        "<none>".into()
    } else {
        roles.join(",")
    }
}

fn ingress_hosts(d: &Value) -> String {
    d.pointer("/spec/rules")
        .and_then(Value::as_array)
        .map(|rules| {
            rules
                .iter()
                .filter_map(|r| r.get("host").and_then(Value::as_str).map(String::from))
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "*".into())
}

fn ingress_address(d: &Value) -> String {
    d.pointer("/status/loadBalancer/ingress")
        .and_then(Value::as_array)
        .map(|ing| {
            ing.iter()
                .filter_map(|i| {
                    i.get("ip")
                        .or_else(|| i.get("hostname"))
                        .and_then(Value::as_str)
                        .map(String::from)
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "<none>".into())
}

fn httproute_hostnames(d: &Value) -> String {
    d.pointer("/spec/hostnames")
        .and_then(Value::as_array)
        .map(|hosts| {
            hosts
                .iter()
                .filter_map(|h| h.as_str().map(String::from))
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "*".into())
}

fn httproute_routes(d: &Value) -> String {
    let mut routes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut add_path = |path: &Value| {
        let kind = path
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("PathPrefix");
        let value = path.get("value").and_then(Value::as_str).unwrap_or("/");
        if seen.insert((kind.to_owned(), value.to_owned())) {
            let label = if kind == "PathPrefix" { "Prefix" } else { kind };
            routes.push(format!("{label} {value}"));
        }
    };
    for rule in array(d, "/spec/rules") {
        let matches = array(rule, "/matches");
        if matches.is_empty() {
            add_path(&Value::Null);
        } else {
            for entry in matches {
                add_path(&entry["path"]);
            }
        }
    }
    if routes.is_empty() {
        "<none>".into()
    } else {
        routes.join(", ")
    }
}

fn count_endpoints(d: &Value) -> Cow<'_, str> {
    let n: usize = d
        .pointer("/subsets")
        .and_then(Value::as_array)
        .map(|subs| {
            subs.iter()
                .map(|s| {
                    s.get("addresses")
                        .and_then(Value::as_array)
                        .map_or(0, |a| a.len())
                        * s.get("ports")
                            .and_then(Value::as_array)
                            .map_or(1, |p| p.len())
                })
                .sum()
        })
        .unwrap_or(0);
    if n == 0 {
        Cow::Borrowed("<none>")
    } else {
        Cow::Owned(n.to_string())
    }
}

fn event_object(d: &Value) -> Cow<'_, str> {
    let Some(obj) = d.get("regarding").or_else(|| d.get("involvedObject")) else {
        return Cow::Borrowed("<none>");
    };
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or_default();
    let name = obj.get("name").and_then(Value::as_str).unwrap_or_default();
    match (kind.is_empty(), name.is_empty()) {
        (false, false) => Cow::Owned(format!("{kind}/{name}")),
        (false, true) => Cow::Borrowed(kind),
        (true, false) => Cow::Borrowed(name),
        (true, true) => Cow::Borrowed("<none>"),
    }
}

fn event_message(d: &Value) -> Cow<'_, str> {
    let message = sget(d, &["message"])
        .or_else(|| sget(d, &["note"]))
        .unwrap_or_default();
    let message = if message.contains(['\n', '\r']) {
        Cow::Owned(message.replace(['\n', '\r'], " "))
    } else {
        Cow::Borrowed(message)
    };
    match humanize_byte_counts(&message) {
        Some(humanized) => Cow::Owned(humanized),
        None => message,
    }
}

/// Rewrite every standalone `<digits> bytes` in `text` into a binary unit
/// scaled to the value (`80474558 bytes` → `76.7 MiB`). Counts below 1 KiB
/// stay as they are. Returns `None` when nothing changed.
fn humanize_byte_counts(text: &str) -> Option<String> {
    const SUFFIX: &str = " bytes";
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit()
            || text[..i]
                .chars()
                .next_back()
                .is_some_and(|c| is_word_char(c) || c == '.')
        {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let end = i + SUFFIX.len();
        if !text[i..].starts_with(SUFFIX) || text[end..].chars().next().is_some_and(is_word_char) {
            continue;
        }
        let Ok(count) = text[start..i].parse::<u64>() else {
            continue;
        };
        if count < 1024 {
            continue;
        }
        let mut value = count as f64 / 1024.0;
        let mut unit = 0;
        while (value * 10.0).round() >= 10240.0 && unit + 1 < UNITS.len() {
            value /= 1024.0;
            unit += 1;
        }
        out.push_str(&text[copied..start]);
        out.push_str(&format!("{value:.1} {}", UNITS[unit]));
        copied = end;
        i = end;
    }
    (copied > 0).then(|| {
        out.push_str(&text[copied..]);
        out
    })
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn event_count(d: &Value) -> i64 {
    iopt(d, &["series", "count"])
        .or_else(|| iopt(d, &["deprecatedCount"]))
        .or_else(|| iopt(d, &["count"]))
        .unwrap_or(1)
}

fn hpa_reference(d: &Value) -> Cow<'_, str> {
    let kind = sget(d, &["spec", "scaleTargetRef", "kind"]).unwrap_or_default();
    let name = sget(d, &["spec", "scaleTargetRef", "name"]).unwrap_or_default();
    match (kind.is_empty(), name.is_empty()) {
        (false, false) => Cow::Owned(format!("{kind}/{name}")),
        (false, true) => Cow::Borrowed(kind),
        (true, false) => Cow::Borrowed(name),
        (true, true) => Cow::Borrowed("<none>"),
    }
}

fn hpa_targets(d: &Value) -> String {
    if let Some(target) = iopt(d, &["spec", "targetCPUUtilizationPercentage"]) {
        let current = iopt(d, &["status", "currentCPUUtilizationPercentage"])
            .map(|n| format!("{n}%"))
            .unwrap_or_else(|| "<unknown>".into());
        return format!("{current}/{target}%");
    }

    let Some(metrics) = d.pointer("/spec/metrics").and_then(Value::as_array) else {
        return "<none>".into();
    };
    if metrics.is_empty() {
        return "<none>".into();
    }

    let current = d
        .pointer("/status/currentMetrics")
        .and_then(Value::as_array);
    let mut targets: Vec<String> = metrics
        .iter()
        .zip(
            current
                .into_iter()
                .flatten()
                .map(Some)
                .chain(std::iter::repeat(None)),
        )
        .take(3)
        .map(|(metric, current)| hpa_metric(metric, current))
        .collect();
    if metrics.len() > 3 {
        targets.push(format!("+{}", metrics.len() - 3));
    }
    targets.join(",")
}

fn hpa_metric(metric: &Value, current: Option<&Value>) -> String {
    let typ = metric
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("Metric");
    let (path, default_name) = match typ {
        "ContainerResource" => ("containerResource", "container"),
        "External" => ("external", "external"),
        "Object" => ("object", "object"),
        "Pods" => ("pods", "pods"),
        "Resource" => ("resource", "resource"),
        _ => ("", typ),
    };
    let name = if path.is_empty() {
        default_name.to_string()
    } else {
        metric
            .pointer(&format!("/{path}/name"))
            .or_else(|| metric.pointer(&format!("/{path}/metric/name")))
            .and_then(Value::as_str)
            .unwrap_or(default_name)
            .to_string()
    };
    let target = if path.is_empty() {
        None
    } else {
        metric.pointer(&format!("/{path}/target"))
    }
    .map(hpa_metric_value)
    .unwrap_or_else(|| "<target>".into());
    let current = if path.is_empty() {
        None
    } else {
        current.and_then(|m| m.pointer(&format!("/{path}/current")))
    }
    .map(hpa_metric_value)
    .unwrap_or_else(|| "?".into());
    format!("{name}: {current}/{target}")
}

fn hpa_metric_value(metric: &Value) -> String {
    if let Some(n) = metric.get("averageUtilization").and_then(Value::as_i64) {
        format!("{n}%")
    } else if let Some(s) = metric.get("averageValue").and_then(Value::as_str) {
        s.to_string()
    } else if let Some(s) = metric.get("value").and_then(Value::as_str) {
        s.to_string()
    } else {
        "?".into()
    }
}

// ----- metrics quantity parsing/formatting -------------------------------

/// Parse a nonnegative Kubernetes CPU quantity (e.g. `250m`, `1`, `140736419n`,
/// `1k`) into millicores.
pub(crate) fn parse_cpu_quantity(s: &str) -> Option<i64> {
    let cores = crate::views::parse_quantity(s)?;
    if cores < 0.0 {
        return None;
    }
    let milli = (cores * 1000.0).round();
    (milli.is_finite() && milli < i64::MAX as f64).then_some(milli as i64)
}

/// Parse a Kubernetes CPU quantity (e.g. `250m`, `1`, `140736419n`) into
/// millicores.
pub fn parse_cpu_milli(s: &str) -> i64 {
    parse_cpu_quantity(s).unwrap_or(0)
}

/// Parse a Kubernetes memory quantity (e.g. `512Mi`, `1Gi`, `2000000`) into bytes.
pub fn parse_mem_bytes(s: &str) -> i64 {
    parse_memory_quantity(s).unwrap_or(0)
}

/// Parse a nonnegative memory quantity with the same units as view columns.
pub(crate) fn parse_memory_quantity(s: &str) -> Option<i64> {
    let bytes = crate::views::parse_quantity(s)?;
    if bytes < 0.0 {
        return None;
    }
    let rounded = bytes.ceil();
    (rounded.is_finite() && rounded < i64::MAX as f64).then_some(rounded as i64)
}

/// A node's allocatable CPU (millicores) and memory (bytes) from
/// `status.allocatable` — the pool the scheduler actually hands out, i.e. the
/// right denominator for "how full is this node".
pub fn node_allocatable(o: &DynamicObject) -> (Option<i64>, Option<i64>) {
    let read = |field: &str, parse: fn(&str) -> i64| {
        o.data
            .pointer(&format!("/status/allocatable/{field}"))
            .and_then(Value::as_str)
            .map(parse)
            .filter(|v| *v > 0)
    };
    (
        read("cpu", parse_cpu_milli),
        read("memory", parse_mem_bytes),
    )
}

pub fn fmt_cpu_sample(milli: Option<i64>) -> String {
    match milli {
        Some(0) => "0m".into(),
        Some(milli) => fmt_cpu(milli),
        None => "-".into(),
    }
}

pub fn fmt_mem_sample(bytes: Option<i64>) -> String {
    match bytes {
        Some(0) => "0Mi".into(),
        Some(bytes) => fmt_mem(bytes),
        None => "-".into(),
    }
}

pub fn fmt_cpu(milli: i64) -> String {
    if milli <= 0 {
        "-".into()
    } else if milli < 1000 {
        format!("{milli}m")
    } else {
        let (mut whole, mut hundredths) = (milli / 1000, (milli % 1000 + 5) / 10);
        if hundredths == 100 {
            (whole, hundredths) = (whole + 1, 0);
        }
        match hundredths {
            0 => whole.to_string(),
            h if h % 10 == 0 => format!("{whole}.{}", h / 10),
            h => format!("{whole}.{h:02}"),
        }
    }
}

pub fn fmt_mem(bytes: i64) -> String {
    if bytes <= 0 {
        return "-".into();
    }
    let ki = bytes as f64 / 1024.0;
    let mi = ki / 1024.0;
    if mi.round() >= 1024.0 {
        let gi = mi / 1024.0;
        if (gi * 10.0).round() >= 10240.0 {
            format!("{:.1}Ti", gi / 1024.0)
        } else {
            format!("{:.1}Gi", gi)
        }
    } else if ki.round() >= 1024.0 {
        format!("{:.0}Mi", mi)
    } else if bytes >= 1024 {
        format!("{:.0}Ki", ki)
    } else {
        "0Mi".into()
    }
}

/// A container's declared CPU/memory requests and limits, in millicores and
/// bytes. `None` marks an unset request or limit so callers can tell a missing
/// declaration apart from an explicit zero.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ContainerResources {
    pub cpu_request: Option<i64>,
    pub cpu_limit: Option<i64>,
    pub mem_request: Option<i64>,
    pub mem_limit: Option<i64>,
}

/// Usage as an integer percentage of `base` (a request or limit). `None` when
/// the base is unset or non-positive, so the UI distinguishes a missing
/// request/limit from a real 0%.
pub fn usage_pct(usage: i64, base: Option<i64>) -> Option<i64> {
    match base {
        Some(b) if b > 0 => Some(((usage as f64 / b as f64) * 100.0).round() as i64),
        _ => None,
    }
}

/// Render a percentage from [`usage_pct`]; `None` (missing request/limit) shows
/// as `-`.
pub fn fmt_pct(pct: Option<i64>) -> String {
    match pct {
        Some(p) => format!("{p}%"),
        None => "-".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_cpu_quantities() {
        assert_eq!(parse_cpu_milli("250m"), 250);
        assert_eq!(parse_cpu_milli("1"), 1000);
        assert_eq!(parse_cpu_milli("2"), 2000);
        assert_eq!(parse_cpu_milli("500000000n"), 500); // nanocores
    }

    #[test]
    fn parses_mem_quantities() {
        assert_eq!(parse_mem_bytes("1Ki"), 1024);
        assert_eq!(parse_mem_bytes("1Mi"), 1024 * 1024);
        assert_eq!(parse_mem_bytes("1Gi"), 1024 * 1024 * 1024);
        assert_eq!(fmt_mem(parse_mem_bytes("512Mi")), "512Mi");
    }

    #[test]
    fn fmt_cpu_switches_to_cores_from_one_core() {
        assert_eq!(fmt_cpu(0), "-");
        assert_eq!(fmt_cpu(250), "250m");
        assert_eq!(fmt_cpu(999), "999m");
        assert_eq!(fmt_cpu(1000), "1");
        assert_eq!(fmt_cpu(1500), "1.5");
        assert_eq!(fmt_cpu(1234), "1.23");
        assert_eq!(fmt_cpu(1004), "1");
        assert_eq!(fmt_cpu(64000), "64");
        assert_eq!(fmt_cpu(1005), "1.01");
        assert_eq!(fmt_cpu(1995), "2");
        assert_eq!(fmt_cpu(1050), "1.05");
        assert_eq!(fmt_cpu(i64::MAX), "9223372036854775.81");
    }

    #[test]
    fn fmt_mem_promotes_to_gi_when_mi_rounds_to_1024() {
        assert_eq!(fmt_mem(1024 * 1024 * 1024 - 1), "1.0Gi");
        assert_eq!(fmt_mem(1_073_293_248), "1.0Gi");
        assert_eq!(fmt_mem(1_073_217_535), "1023Mi");
    }

    #[test]
    fn fmt_mem_formats_kibibytes_and_promotes_to_tebibytes() {
        const KI: i64 = 1024;
        const GI: i64 = 1024 * 1024 * 1024;
        const TI: i64 = 1024 * GI;
        assert_eq!(fmt_mem(0), "-");
        assert_eq!(fmt_mem(-5), "-");
        assert_eq!(fmt_mem(1), "0Mi");
        assert_eq!(fmt_mem(KI), "1Ki");
        assert_eq!(fmt_mem(256 * KI), "256Ki");
        assert_eq!(fmt_mem(511 * KI), "511Ki");
        assert_eq!(fmt_mem(512 * KI), "512Ki");
        assert_eq!(fmt_mem(1023 * KI), "1023Ki");
        assert_eq!(fmt_mem(1024 * KI - 513), "1023Ki");
        assert_eq!(fmt_mem(1024 * KI - 512), "1Mi");
        assert_eq!(fmt_mem(1024 * KI), "1Mi");
        assert_eq!(fmt_mem(1023 * GI), "1023.0Gi");
        assert_eq!(fmt_mem(TI - 1), "1.0Ti");
        assert_eq!(fmt_mem(TI), "1.0Ti");
        assert_eq!(fmt_mem(2 * TI + 512 * GI), "2.5Ti");
    }

    #[test]
    fn parse_leading_num_handles_hyphens_ranges_and_overflow() {
        assert_eq!(parse_leading_num("3"), 3.0);
        assert_eq!(parse_leading_num("1/2"), 1.0);
        assert_eq!(parse_leading_num("<none>"), 0.0);
        assert_eq!(parse_leading_num("10-20"), 10.0);
        assert_eq!(parse_leading_num("foo-bar 5"), 5.0);
        assert_eq!(parse_leading_num("-5"), -5.0);
        assert_eq!(parse_leading_num("-5-10"), -5.0);
        assert_eq!(parse_leading_num("--5"), -5.0);
        assert_eq!(parse_leading_num("-"), 0.0);
        assert_eq!(parse_leading_num(&"9".repeat(400)), 0.0);
    }

    #[test]
    fn unified_quantity_parsers_handle_all_k8s_suffixes_and_reject_invalid() {
        assert_eq!(parse_cpu_milli("1k"), 1_000_000);
        assert_eq!(parse_cpu_quantity("1500u"), Some(2));
        assert_eq!(parse_cpu_quantity("NaN"), None);
        assert_eq!(parse_cpu_quantity("inf"), None);
        assert_eq!(parse_cpu_quantity("-1m"), None);
        assert_eq!(parse_cpu_quantity("1e30"), None);
        assert_eq!(
            parse_memory_quantity("1Ti"),
            Some(1024 * 1024 * 1024 * 1024)
        );
        assert_eq!(parse_memory_quantity("8Ei"), None);
        assert_eq!(parse_memory_quantity("NaN"), None);
        assert_eq!(parse_memory_quantity("inf"), None);
    }

    #[test]
    fn usage_percent_distinguishes_missing_base_from_zero() {
        // Half of a 250m request rounds to 50%.
        assert_eq!(usage_pct(125, Some(250)), Some(50));
        // A measured zero against a real request is 0%, not "missing".
        assert_eq!(usage_pct(0, Some(250)), Some(0));
        // No request/limit declared -> None, so the UI shows "-".
        assert_eq!(usage_pct(125, None), None);
        assert_eq!(usage_pct(125, Some(0)), None);
        assert_eq!(fmt_pct(usage_pct(125, Some(250))), "50%");
        assert_eq!(fmt_pct(usage_pct(125, None)), "-");
    }

    #[test]
    fn humanize_buckets() {
        assert_eq!(humanize(45), "45s");
        assert_eq!(humanize(90), "1m");
        assert_eq!(humanize(3661), "1h1m");
        assert_eq!(humanize(90_000), "1d1h");
        assert_eq!(humanize(700_000), "8d");
    }

    fn obj(v: serde_json::Value) -> DynamicObject {
        serde_json::from_value(v).unwrap()
    }

    /// Every elapsed-time cell reads the frame's clock, never its own. Fixing
    /// `now` makes the rendered value exact instead of racing the wall clock.
    #[test]
    fn elapsed_cells_measure_against_the_frame_clock() {
        let created = "2026-09-05T12:00:00Z";
        let now = created.parse::<Timestamp>().unwrap().as_second() + 3600 + 120;

        let p = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web", "creationTimestamp": created},
            "status": {"phase": "Running"}
        }));

        assert_eq!(age(&p, now), "1h2m");
        assert_eq!(age_secs(&p, now), Some(3720));
        assert_eq!(
            volatile_cell(&p, "pods", "AGE", now).as_deref(),
            Some("1h2m")
        );
    }

    /// A running Job's DURATION also ends at the frame clock, so the whole row
    /// is measured against one instant.
    #[test]
    fn a_running_job_measures_its_duration_against_the_frame_clock() {
        let start = "2026-09-05T12:00:00Z";
        let now = start.parse::<Timestamp>().unwrap().as_second() + 45;
        let j = obj(json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "backup"},
            "status": {"startTime": start}
        }));

        assert_eq!(job_duration_secs(&j, now), Some(45));
        assert_eq!(
            volatile_cell(&j, "jobs", "DURATION", now).as_deref(),
            Some("45s")
        );

        // A finished Job measures start-to-completion and ignores the clock.
        let done = obj(json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "backup"},
            "status": {"startTime": start, "completionTime": "2026-09-05T12:00:30Z"}
        }));
        assert_eq!(job_duration_secs(&done, now), Some(30));
        assert_eq!(job_duration_secs(&done, now + 10_000), Some(30));
    }

    /// The point of one reading per frame: two rows created a hair apart can
    /// never be measured against two different "now"s, whatever the clock does
    /// between them.
    #[test]
    fn one_frame_clock_keeps_rows_consistent() {
        let base = "2026-09-05T12:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_second();
        let row = |created: i64| {
            obj(json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {
                    "name": "web",
                    "creationTimestamp": Timestamp::from_second(created)
                        .unwrap()
                        .to_string(),
                },
                "status": {"phase": "Running"}
            }))
        };
        // Both created 59s before the frame's instant.
        let now = base + 59;
        assert_eq!(age(&row(base), now), age(&row(base), now));
        assert_eq!(age(&row(base), now), "59s");
        // One second later both roll over together, never one at a time.
        assert_eq!(age(&row(base), now + 1), "1m");
    }

    #[test]
    fn pod_cells_summarize_status_and_restarts() {
        let p = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app"}, {"name": "worker"}]
            },
            "status": {
                "phase": "Running",
                "podIP": "10.0.0.5",
                "containerStatuses": [
                    {"name": "app", "ready": true, "restartCount": 2,
                     "state": {"running": {}}},
                    {"name": "worker", "ready": false, "restartCount": 0,
                     "state": {"waiting": {"reason": "CrashLoopBackOff"}}}
                ]
            }
        }));
        let (cells, status_idx) = cells(&p, "", "pods", now_secs());
        assert_eq!(cells[0], "web");
        assert_eq!(cells[1], "1/2"); // ready
        assert_eq!(cells[2], "CrashLoopBackOff"); // waiting reason overrides phase
        assert_eq!(cells[3], "2"); // total restarts
        assert_eq!(cells[4], "10.0.0.5");
        assert_eq!(cells[5], "node-1");
        assert_eq!(status_idx, Some(2));
    }

    #[test]
    fn pod_ready_counts_containers_the_kubelet_has_not_reported() {
        // Nothing scheduled the pod, so no kubelet has published a
        // `containerStatuses` entry for either container. kubectl reads the
        // spec and shows `0/2`; counting statuses would show `0/0` and read
        // like a pod with nothing in it.
        let p = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"containers": [{"name": "app"}, {"name": "worker"}]},
            "status": {
                "phase": "Pending",
                "conditions": [{"type": "PodScheduled", "status": "False",
                                "reason": "Unschedulable"}]
            }
        }));
        let (c, _) = cells(&p, "", "pods", now_secs());
        assert_eq!(c[1], "0/2");
        assert_eq!(c[2], "Pending");
        assert_eq!(c[3], "0");

        // A truncated object with no spec still counts what did report,
        // rather than claiming more ready containers than it has.
        let p = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web", "namespace": "default"},
            "status": {"phase": "Running", "containerStatuses": [
                {"name": "app", "ready": true, "restartCount": 0,
                 "state": {"running": {}}}
            ]}
        }));
        assert_eq!(cells(&p, "", "pods", now_secs()).0[1], "1/1");
    }

    #[test]
    fn pod_ready_counts_native_sidecars_but_not_plain_init_containers() {
        let pod = |proxy_ready: bool| {
            obj(json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "web", "namespace": "default"},
                "spec": {
                    "containers": [{"name": "app"}],
                    "initContainers": [
                        {"name": "migrate"},
                        {"name": "proxy", "restartPolicy": "Always"}
                    ]
                },
                "status": {
                    "phase": "Running",
                    "initContainerStatuses": [
                        {"name": "migrate", "ready": false, "restartCount": 7,
                         "state": {"terminated": {"reason": "Completed", "exitCode": 0}}},
                        {"name": "proxy", "ready": proxy_ready, "restartCount": 3,
                         "state": {"running": {}}}
                    ],
                    "containerStatuses": [
                        {"name": "app", "ready": true, "restartCount": 1,
                         "state": {"running": {}}}
                    ]
                }
            }))
        };

        // The sidecar runs for the pod's whole life, so it is a container on
        // both sides of the fraction. `migrate` has already exited and is on
        // neither side, restarts included.
        let (c, _) = cells(&pod(true), "", "pods", now_secs());
        assert_eq!(c[1], "2/2");
        assert_eq!(c[3], "4");

        // A sidecar failing its readiness probe holds the pod short of ready.
        assert_eq!(cells(&pod(false), "", "pods", now_secs()).0[1], "1/2");
    }

    fn deploy(spec_replicas: i64, status: serde_json::Value) -> DynamicObject {
        obj(json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"replicas": spec_replicas},
            "status": status
        }))
    }

    #[test]
    fn deployment_status_reflects_replica_health() {
        // All ready → healthy.
        let d = deploy(
            3,
            json!({"replicas": 3, "readyReplicas": 3, "updatedReplicas": 3}),
        );
        let (c, status_idx) = cells(&d, "apps", "deployments", now_secs());
        assert_eq!(c[1], "3/3");
        assert_eq!(c[2], "Ready");
        assert_eq!(status_idx, Some(2));

        // Zero ready with replicas desired → unavailable (red).
        let d = deploy(
            3,
            json!({"replicas": 3, "readyReplicas": 0, "updatedReplicas": 3}),
        );
        assert_eq!(
            cells(&d, "apps", "deployments", now_secs()).0[2],
            "Unavailable"
        );

        // Rollout replacing pods (updated < desired) → progressing.
        let d = deploy(
            3,
            json!({"replicas": 4, "readyReplicas": 2, "updatedReplicas": 1}),
        );
        assert_eq!(
            cells(&d, "apps", "deployments", now_secs()).0[2],
            "Progressing"
        );

        // Fully rolled out but pods unready (crash loops, failed probes) →
        // degraded, not "progressing" — nothing is coming to fix it.
        let d = deploy(
            3,
            json!({"replicas": 3, "readyReplicas": 2, "updatedReplicas": 3}),
        );
        assert_eq!(
            cells(&d, "apps", "deployments", now_secs()).0[2],
            "Degraded"
        );

        // Scaled to zero reads faded, not broken.
        let d = deploy(0, json!({}));
        assert_eq!(
            cells(&d, "apps", "deployments", now_secs()).0[2],
            "ScaledDown"
        );
        // ... and still tearing down reads transitional.
        let d = deploy(0, json!({"replicas": 2, "readyReplicas": 2}));
        assert_eq!(
            cells(&d, "apps", "deployments", now_secs()).0[2],
            "Progressing"
        );
    }

    #[test]
    fn deployment_status_honors_conditions() {
        // ProgressDeadlineExceeded → the rollout gave up.
        let d = deploy(
            3,
            json!({
                "replicas": 3, "readyReplicas": 1, "updatedReplicas": 3,
                "conditions": [{"type": "Progressing", "status": "False",
                                "reason": "ProgressDeadlineExceeded"}]
            }),
        );
        assert_eq!(cells(&d, "apps", "deployments", now_secs()).0[2], "Stalled");

        // Available=False overrides a numerically-satisfied ready count.
        let d = deploy(
            3,
            json!({
                "replicas": 3, "readyReplicas": 3, "updatedReplicas": 3,
                "conditions": [{"type": "Available", "status": "False"}]
            }),
        );
        assert_eq!(
            cells(&d, "apps", "deployments", now_secs()).0[2],
            "Unavailable"
        );
    }

    #[test]
    fn statefulset_daemonset_replicaset_status() {
        let sts = obj(json!({
            "apiVersion": "apps/v1", "kind": "StatefulSet",
            "metadata": {"name": "db", "namespace": "default"},
            "spec": {"replicas": 3},
            "status": {"replicas": 3, "readyReplicas": 2, "updatedReplicas": 2}
        }));
        // Rolling update in flight (updated < desired) → progressing.
        assert_eq!(
            cells(&sts, "apps", "statefulsets", now_secs()).0[2],
            "Progressing"
        );

        let ds = obj(json!({
            "apiVersion": "apps/v1", "kind": "DaemonSet",
            "metadata": {"name": "agent", "namespace": "default"},
            "status": {"desiredNumberScheduled": 5, "currentNumberScheduled": 5,
                       "numberReady": 3, "updatedNumberScheduled": 5}
        }));
        // Fully rolled out, nodes unready → degraded. STATUS follows AVAILABLE.
        assert_eq!(
            cells(&ds, "apps", "daemonsets", now_secs()).0[5],
            "Degraded"
        );

        // An old, scaled-down ReplicaSet must read faded, not broken.
        let rs = obj(json!({
            "apiVersion": "apps/v1", "kind": "ReplicaSet",
            "metadata": {"name": "web-abc", "namespace": "default"},
            "spec": {"replicas": 0},
            "status": {"replicas": 0}
        }));
        assert_eq!(
            cells(&rs, "apps", "replicasets", now_secs()).0[4],
            "ScaledDown"
        );

        // spec.replicas unset defaults to 1 — a bare RS with one ready pod
        // is healthy, not degraded.
        let rs = obj(json!({
            "apiVersion": "apps/v1", "kind": "ReplicaSet",
            "metadata": {"name": "web-abc", "namespace": "default"},
            "status": {"replicas": 1, "readyReplicas": 1}
        }));
        assert_eq!(cells(&rs, "apps", "replicasets", now_secs()).0[4], "Ready");
    }

    #[test]
    fn terminating_workload_reads_terminating() {
        let d = obj(json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default",
                         "deletionTimestamp": "2024-01-01T00:00:00Z"},
            "spec": {"replicas": 3},
            "status": {"replicas": 3, "readyReplicas": 3, "updatedReplicas": 3}
        }));
        assert_eq!(
            cells(&d, "apps", "deployments", now_secs()).0[2],
            "Terminating"
        );
    }

    #[test]
    fn node_cells_count_taints() {
        let n = obj(json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "cp-1",
                         "labels": {"node-role.kubernetes.io/control-plane": ""}},
            "spec": {"taints": [
                {"key": "node-role.kubernetes.io/control-plane", "effect": "NoSchedule"},
                {"key": "dedicated", "value": "gpu", "effect": "NoExecute"}
            ]},
            "status": {"conditions": [{"type": "Ready", "status": "True"}],
                       "nodeInfo": {"kubeletVersion": "v1.31.0"}}
        }));
        let (node_cells, status_idx) = cells(&n, "", "nodes", now_secs());
        assert_eq!(node_cells[0], "cp-1");
        assert_eq!(node_cells[1], "Ready");
        assert_eq!(node_cells[2], "control-plane");
        assert_eq!(node_cells[3], "2");
        assert_eq!(node_cells[4], "v1.31.0");
        assert_eq!(status_idx, Some(1));

        let bare = obj(json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "w-1"}}));
        let (bare_cells, _) = cells(&bare, "", "nodes", now_secs());
        assert_eq!(bare_cells[3], "0");
    }

    #[test]
    fn node_status_matches_kubernetes_state_matrix() {
        let cases = [
            (Some("True"), false, "Ready"),
            (Some("True"), true, "Ready,SchedulingDisabled"),
            (Some("False"), false, "NotReady"),
            (Some("False"), true, "NotReady,SchedulingDisabled"),
            (Some("Unknown"), false, "NotReady"),
            (Some("Unknown"), true, "NotReady,SchedulingDisabled"),
            (None, false, "Unknown"),
            (None, true, "Unknown,SchedulingDisabled"),
        ];

        for (ready, unschedulable, expected) in cases {
            let conditions = ready.map_or_else(
                || json!([]),
                |status| json!([{"type": "Ready", "status": status}]),
            );
            let n = obj(json!({
                "apiVersion": "v1", "kind": "Node",
                "metadata": {"name": "worker-1"},
                "spec": {"unschedulable": unschedulable},
                "status": {"conditions": conditions}
            }));

            assert_eq!(cells(&n, "", "nodes", now_secs()).0[1], expected);
        }
    }

    #[test]
    fn service_external_ip_pending() {
        let s = obj(json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "lb"},
            "spec": {"type": "LoadBalancer", "clusterIP": "10.1.1.1",
                     "ports": [{"port": 80, "protocol": "TCP"}]},
            "status": {"loadBalancer": {}}
        }));
        let (cells, _) = cells(&s, "", "services", now_secs());
        assert_eq!(cells[1], "LoadBalancer");
        assert_eq!(cells[3], "<pending>");
        assert_eq!(cells[4], "80/TCP");
    }

    #[test]
    fn crd_cells_show_group_kind_versions_scope() {
        let crd = obj(json!({
            "apiVersion": "apiextensions.k8s.io/v1",
            "kind": "CustomResourceDefinition",
            "metadata": {"name": "widgets.example.com"},
            "spec": {
                "group": "example.com",
                "names": {"plural": "widgets", "kind": "Widget"},
                "scope": "Namespaced",
                "versions": [
                    {"name": "v1beta1", "served": true, "storage": false},
                    {"name": "v1", "served": true, "storage": true}
                ]
            }
        }));
        assert_eq!(
            headers("apiextensions.k8s.io", "customresourcedefinitions"),
            vec!["NAME", "GROUP", "KIND", "VERSIONS", "SCOPE", "AGE"]
        );
        let (cells, _) = cells(
            &crd,
            "apiextensions.k8s.io",
            "customresourcedefinitions",
            now_secs(),
        );
        assert_eq!(cells[0], "widgets.example.com");
        assert_eq!(cells[1], "example.com");
        assert_eq!(cells[2], "Widget");
        assert_eq!(cells[3], "v1beta1,v1");
        assert_eq!(cells[4], "Namespaced");
    }

    #[test]
    fn kustomization_cells_show_ready_condition_and_revision() {
        let ks = obj(json!({
            "apiVersion": "kustomize.toolkit.fluxcd.io/v1",
            "kind": "Kustomization",
            "metadata": {"name": "apps", "namespace": "flux-system"},
            "spec": {"suspend": false},
            "status": {
                "lastAppliedRevision": "main@sha1:abc123",
                "conditions": [
                    {"type": "Reconciling", "status": "False"},
                    {"type": "Ready", "status": "True",
                     "message": "Applied revision: main@sha1:abc123"}
                ]
            }
        }));
        let (cells, status_idx) = cells(
            &ks,
            "kustomize.toolkit.fluxcd.io",
            "kustomizations",
            now_secs(),
        );
        assert_eq!(cells[0], "apps");
        assert_eq!(cells[1], "True");
        assert_eq!(cells[2], "false");
        assert_eq!(cells[3], "Applied revision: main@sha1:abc123");
        assert_eq!(cells[4], "main@sha1:abc123");
        assert_eq!(status_idx, Some(1));
    }

    #[test]
    fn helmrelease_cells_fall_back_to_history_revision() {
        let hr = obj(json!({
            "apiVersion": "helm.toolkit.fluxcd.io/v2",
            "kind": "HelmRelease",
            "metadata": {"name": "podinfo", "namespace": "default"},
            "spec": {"suspend": true},
            "status": {
                "history": [{"chartVersion": "6.5.4"}],
                "conditions": [
                    {"type": "Ready", "status": "False",
                     "message": "install retries exhausted"}
                ]
            }
        }));
        let (cells, status_idx) = cells(&hr, "helm.toolkit.fluxcd.io", "helmreleases", now_secs());
        assert_eq!(cells[1], "False");
        assert_eq!(cells[2], "true");
        assert_eq!(cells[3], "install retries exhausted");
        assert_eq!(cells[4], "6.5.4");
        assert_eq!(status_idx, Some(1));
    }

    #[test]
    fn flux_source_cells_show_ready_revision_url() {
        let git = obj(json!({
            "apiVersion": "source.toolkit.fluxcd.io/v1",
            "kind": "GitRepository",
            "metadata": {"name": "apps", "namespace": "flux-system"},
            "spec": {"url": "https://github.com/example/apps", "suspend": true},
            "status": {
                "artifact": {"revision": "main@sha1:abc123"},
                "conditions": [
                    {"type": "Ready", "status": "True", "message": "stored artifact"}
                ]
            }
        }));
        let (cells, status_idx) = cells(
            &git,
            "source.toolkit.fluxcd.io",
            "gitrepositories",
            now_secs(),
        );
        assert_eq!(
            headers("source.toolkit.fluxcd.io", "gitrepositories"),
            vec![
                "NAME",
                "READY",
                "SUSPENDED",
                "MESSAGE",
                "REVISION",
                "URL",
                "AGE"
            ]
        );
        assert_eq!(cells[0], "apps");
        assert_eq!(cells[1], "True");
        assert_eq!(cells[2], "true");
        assert_eq!(cells[3], "stored artifact");
        assert_eq!(cells[4], "main@sha1:abc123");
        assert_eq!(cells[5], "https://github.com/example/apps");
        assert_eq!(status_idx, Some(1));
    }

    #[test]
    fn bucket_cells_build_url_from_endpoint_and_bucket_name() {
        let bucket = obj(json!({
            "apiVersion": "source.toolkit.fluxcd.io/v1beta2",
            "kind": "Bucket",
            "metadata": {"name": "charts"},
            "spec": {"endpoint": "https://s3.example.com/", "bucketName": "charts"},
            "status": {
                "artifact": {"revision": "sha256:abc123"},
                "conditions": [{"type": "Ready", "status": "False", "message": "denied"}]
            }
        }));
        let (cells, status_idx) = cells(&bucket, "source.toolkit.fluxcd.io", "buckets", now_secs());
        assert_eq!(cells[1], "False");
        assert_eq!(cells[2], "false");
        assert_eq!(cells[3], "denied");
        assert_eq!(cells[4], "sha256:abc123");
        assert_eq!(cells[5], "https://s3.example.com/charts");
        assert_eq!(status_idx, Some(1));
    }

    #[test]
    fn job_cells_include_duration() {
        let job = obj(json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "migrate"},
            "spec": {"completions": 3},
            "status": {
                "succeeded": 2,
                "startTime": "2024-01-01T00:00:00Z",
                "completionTime": "2024-01-01T01:05:00Z"
            }
        }));
        let (cells, _) = cells(&job, "batch", "jobs", now_secs());
        assert_eq!(
            headers("batch", "jobs"),
            vec!["NAME", "STATUS", "COMPLETIONS", "DURATION", "AGE"]
        );
        assert_eq!(cells[2], "2/3");
        assert_eq!(cells[3], "1h5m");
    }

    #[test]
    fn cronjob_cells_include_last_schedule() {
        let cron = obj(json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"name": "backup"},
            "spec": {"schedule": "*/15 * * * *", "suspend": false},
            "status": {"active": [{"name": "backup-1"}]}
        }));
        let (cells, _) = cells(&cron, "batch", "cronjobs", now_secs());
        assert_eq!(
            headers("batch", "cronjobs"),
            vec![
                "NAME",
                "STATUS",
                "SCHEDULE",
                "SUSPEND",
                "ACTIVE",
                "LAST-SCHEDULE",
                "AGE"
            ]
        );
        assert_eq!(cells[1], "Running");
        assert_eq!(cells[2], "*/15 * * * *");
        assert_eq!(cells[3], "false");
        assert_eq!(cells[4], "1");
        assert_eq!(cells[5], "<none>");
    }

    #[test]
    fn event_cells_show_object_message_and_count() {
        let event = obj(json!({
            "apiVersion": "events.k8s.io/v1",
            "kind": "Event",
            "metadata": {"name": "nginx.abc"},
            "type": "Warning",
            "reason": "BackOff",
            "regarding": {"kind": "Pod", "name": "nginx"},
            "note": "Back-off restarting\nfailed container",
            "series": {"count": 7}
        }));
        let (cells, status_idx) = cells(&event, "", "events", now_secs());
        assert_eq!(
            headers("", "events"),
            vec![
                "NAME",
                "LAST-SEEN",
                "TYPE",
                "REASON",
                "OBJECT",
                "MESSAGE",
                "COUNT",
                "AGE"
            ]
        );
        assert_eq!(cells[2], "Warning");
        assert_eq!(cells[3], "BackOff");
        assert_eq!(cells[4], "Pod/nginx");
        assert_eq!(cells[5], "Back-off restarting failed container");
        assert_eq!(cells[6], "7");
        assert_eq!(status_idx, None);
    }

    #[test]
    fn humanize_byte_counts_scales_each_value() {
        assert_eq!(
            humanize_byte_counts("Image size: 80474558 bytes.").as_deref(),
            Some("Image size: 76.7 MiB.")
        );
        assert_eq!(
            humanize_byte_counts("2048 bytes then 3221225472 bytes").as_deref(),
            Some("2.0 KiB then 3.0 GiB")
        );
        assert_eq!(
            humanize_byte_counts("1048575 bytes then 1073741823 bytes").as_deref(),
            Some("1.0 MiB then 1.0 GiB")
        );
        assert_eq!(
            humanize_byte_counts("1048524 bytes").as_deref(),
            Some("1023.9 KiB")
        );
        assert_eq!(humanize_byte_counts("wrote 512 bytes"), None);
        assert_eq!(humanize_byte_counts("v1.80474558 bytes"), None);
        assert_eq!(humanize_byte_counts("x80474558 bytes"), None);
        assert_eq!(humanize_byte_counts("80474558 bytesize"), None);
        assert_eq!(humanize_byte_counts("80474558 Bytes"), None);
        assert_eq!(humanize_byte_counts("café2048 bytes"), None);
        assert_eq!(humanize_byte_counts("buffer_2048 bytes"), None);
        assert_eq!(humanize_byte_counts("2048 bytes_suffix"), None);
        assert_eq!(humanize_byte_counts("2048 bytesé"), None);
        assert_eq!(
            humanize_byte_counts("é 2048 bytes é").as_deref(),
            Some("é 2.0 KiB é")
        );
        assert_eq!(humanize_byte_counts("99999999999999999999 bytes"), None);
        assert_eq!(humanize_byte_counts("no counts here"), None);
    }

    #[test]
    fn hpa_cells_show_reference_targets_and_replicas() {
        let hpa = obj(json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "web"},
            "spec": {
                "scaleTargetRef": {"kind": "Deployment", "name": "web"},
                "minReplicas": 2,
                "maxReplicas": 10,
                "metrics": [{
                    "type": "Resource",
                    "resource": {
                        "name": "cpu",
                        "target": {"type": "Utilization", "averageUtilization": 80}
                    }
                }]
            },
            "status": {
                "currentReplicas": 4,
                "currentMetrics": [{
                    "type": "Resource",
                    "resource": {
                        "name": "cpu",
                        "current": {"averageUtilization": 42}
                    }
                }]
            }
        }));
        let (cells, _) = cells(&hpa, "autoscaling", "horizontalpodautoscalers", now_secs());
        assert_eq!(
            headers("autoscaling", "horizontalpodautoscalers"),
            vec![
                "NAME",
                "REFERENCE",
                "TARGETS",
                "MINPODS",
                "MAXPODS",
                "REPLICAS",
                "AGE"
            ]
        );
        assert_eq!(cells[1], "Deployment/web");
        assert_eq!(cells[2], "cpu: 42%/80%");
        assert_eq!(cells[3], "2");
        assert_eq!(cells[4], "10");
        assert_eq!(cells[5], "4");
    }

    #[test]
    fn flux_object_without_status_reads_unknown() {
        let ks = obj(json!({
            "apiVersion": "kustomize.toolkit.fluxcd.io/v1",
            "kind": "Kustomization",
            "metadata": {"name": "new"}
        }));
        let (cells, _) = cells(
            &ks,
            "kustomize.toolkit.fluxcd.io",
            "kustomizations",
            now_secs(),
        );
        assert_eq!(cells[1], "Unknown");
        assert_eq!(cells[2], "false");
        assert_eq!(cells[3], "");
        assert_eq!(cells[4], "");
    }

    #[test]
    fn flux_operator_cells_show_inventory_inputs_and_annotation_suspend() {
        let rset = obj(json!({
            "apiVersion": "fluxcd.controlplane.io/v1",
            "kind": "ResourceSet",
            "metadata": {
                "name": "apps",
                "annotations": {"fluxcd.controlplane.io/reconcile": "disabled"}
            },
            "status": {
                "conditions": [{"type": "Ready", "status": "True", "message": "Reconciliation finished"}],
                "lastAppliedRevision": "sha256:abc",
                "inventory": {"entries": [
                    {"id": "apps_web_apps_Deployment", "v": "v1"},
                    {"id": "apps_web__Service", "v": "v1"}
                ]}
            }
        }));
        assert_eq!(
            headers("fluxcd.controlplane.io", "resourcesets"),
            [
                "NAME",
                "READY",
                "SUSPENDED",
                "MESSAGE",
                "REVISION",
                "RESOURCES",
                "AGE"
            ]
        );
        let (row, status_idx) = cells(&rset, "fluxcd.controlplane.io", "resourcesets", now_secs());
        assert_eq!(
            &row[..6],
            [
                "apps",
                "True",
                "true",
                "Reconciliation finished",
                "sha256:abc",
                "2"
            ]
        );
        assert_eq!(status_idx, Some(1));

        let instance = obj(json!({
            "apiVersion": "fluxcd.controlplane.io/v1",
            "kind": "FluxInstance",
            "metadata": {
                "name": "flux",
                "annotations": {"fluxcd.controlplane.io/reconcile": "enabled"}
            },
            "status": {"lastAttemptedRevision": "v2.7.0@sha256:def"}
        }));
        let (row, _) = cells(
            &instance,
            "fluxcd.controlplane.io",
            "fluxinstances",
            now_secs(),
        );
        assert_eq!(
            &row[..6],
            ["flux", "Unknown", "false", "", "v2.7.0@sha256:def", "0"]
        );

        let provider = obj(json!({
            "apiVersion": "fluxcd.controlplane.io/v1",
            "kind": "ResourceSetInputProvider",
            "metadata": {"name": "prs"},
            "status": {
                "lastExportedRevision": "sha256:123",
                "exportedInputs": [{"id": "1"}, {"id": "2"}, {"id": "3"}]
            }
        }));
        assert_eq!(
            headers("fluxcd.controlplane.io", "resourcesetinputproviders"),
            [
                "NAME",
                "READY",
                "SUSPENDED",
                "MESSAGE",
                "REVISION",
                "INPUTS",
                "AGE"
            ]
        );
        let (row, _) = cells(
            &provider,
            "fluxcd.controlplane.io",
            "resourcesetinputproviders",
            now_secs(),
        );
        assert_eq!(&row[2..6], ["false", "", "sha256:123", "3"]);

        // Same plural in another group gets no curated columns.
        assert!(!has_curated("example.com", "resourcesets"));
    }

    #[test]
    fn flux_operator_counts_sort_numerically_ready_as_text() {
        use crate::views::SortValue;
        let rset = |entries: usize| {
            obj(json!({
                "apiVersion": "fluxcd.controlplane.io/v1",
                "kind": "ResourceSet",
                "metadata": {"name": "apps"},
                "status": {
                    "conditions": [{"type": "Ready", "status": "True"}],
                    "inventory": {"entries": vec![json!({"id": "a_b__C", "v": "v1"}); entries]}
                }
            }))
        };
        let spec = build_spec("fluxcd.controlplane.io", "resourcesets", None, None, false);
        let count = |n| match spec.sort_value(&rset(n), "RESOURCES", now_secs()).unwrap() {
            SortValue::Num(n) => n,
            SortValue::Text(t) => panic!("RESOURCES must sort as a number, got {t}"),
        };
        assert!(count(9) < count(10));
        assert!(matches!(
            spec.sort_value(&rset(1), "READY", now_secs()).unwrap(),
            SortValue::Text(_)
        ));
    }

    #[test]
    fn ingress_cells_show_class_hosts_and_address() {
        let ing = obj(json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "Ingress",
            "metadata": {"name": "web"},
            "spec": {
                "ingressClassName": "nginx",
                "rules": [{"host": "app.example.com"}, {"host": "api.example.com"}]
            },
            "status": {"loadBalancer": {"ingress": [{"ip": "203.0.113.10"}]}}
        }));
        let (cells, _) = cells(&ing, "networking.k8s.io", "ingresses", now_secs());
        assert_eq!(
            headers("networking.k8s.io", "ingresses"),
            ["NAME", "CLASS", "HOSTS", "ADDRESS", "AGE"]
        );
        assert_eq!(cells[1], "nginx");
        assert_eq!(cells[2], "app.example.com,api.example.com");
        assert_eq!(cells[3], "203.0.113.10");
    }

    #[test]
    fn ingress_address_falls_back_to_hostname_then_none() {
        let hostname = obj(json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
            "metadata": {"name": "lb"},
            "status": {"loadBalancer": {"ingress": [{"hostname": "abc.elb.amazonaws.com"}]}}
        }));
        assert_eq!(
            cells(&hostname, "networking.k8s.io", "ingresses", now_secs()).0[3],
            "abc.elb.amazonaws.com"
        );

        let pending = obj(json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
            "metadata": {"name": "pending"}
        }));
        assert_eq!(
            cells(&pending, "networking.k8s.io", "ingresses", now_secs()).0[3],
            "<none>"
        );
    }

    #[test]
    fn httproute_cells_show_hostnames() {
        let route = obj(json!({
            "apiVersion": "gateway.networking.k8s.io/v1",
            "kind": "HTTPRoute",
            "metadata": {"name": "web"},
            "spec": {"hostnames": ["app.example.com", "www.example.com"]}
        }));
        let (row, idx) = cells(
            &route,
            "gateway.networking.k8s.io",
            "httproutes",
            now_secs(),
        );
        assert_eq!(
            headers("gateway.networking.k8s.io", "httproutes"),
            ["NAME", "HOSTNAMES", "ROUTES", "AGE"]
        );
        assert_eq!(row[1], "app.example.com,www.example.com");
        assert_eq!(idx, None);

        let wildcard = obj(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "HTTPRoute",
            "metadata": {"name": "any"}
        }));
        assert_eq!(
            cells(
                &wildcard,
                "gateway.networking.k8s.io",
                "httproutes",
                now_secs()
            )
            .0[1],
            "*"
        );
    }

    #[test]
    fn httproute_routes_collect_all_matches_and_defaults() {
        let data = json!({"spec": {"rules": [
            {"matches": [
                {"path": {"type": "PathPrefix", "value": "/api"}},
                {"path": {"type": "Exact", "value": "/api"}},
                {"path": {"value": "/api"}}
            ]},
            {"matches": [
                {"path": {"type": "RegularExpression", "value": "/v[0-9]+"}},
                {"headers": [{"name": "x-team", "value": "a"}]},
                {"path": {"type": "Exact"}}
            ]},
            {},
            {"matches": []},
            {"matches": [{"path": {}}]}
        ]}});
        assert_eq!(
            httproute_routes(&data),
            "Prefix /api, Exact /api, RegularExpression /v[0-9]+, Prefix /, Exact /"
        );
        for data in [json!({}), json!({"spec": {"rules": []}})] {
            assert_eq!(httproute_routes(&data), "<none>");
        }
        for rule in [json!({}), json!({"matches": []}), json!({"matches": [{}]})] {
            assert_eq!(
                httproute_routes(&json!({"spec": {"rules": [rule]}})),
                "Prefix /"
            );
        }
    }

    #[test]
    fn unknown_kind_falls_back_to_name_age() {
        let o = obj(json!({
            "apiVersion": "example.com/v1", "kind": "Widget",
            "metadata": {"name": "thingy"}
        }));
        let (cells, idx) = cells(&o, "example.com", "widgets", now_secs());
        assert_eq!(cells[0], "thingy");
        assert_eq!(cells.len(), 2);
        assert_eq!(idx, None);
    }

    #[test]
    fn argocd_application_cells_read_sync_health_and_revision() {
        let a = obj(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "Application",
            "metadata": {"name": "guestbook", "namespace": "argocd"},
            "spec": {"project": "default",
                     "syncPolicy": {"automated": {"prune": true, "selfHeal": true}}},
            "status": {
                "sync": {"status": "OutOfSync",
                         "revision": "53e28ff20cc530b9ada2173fbbd64d48338583ba"},
                "health": {"status": "Degraded"}
            }
        }));
        let (cells, status_idx) = cells(&a, "argoproj.io", "applications", now_secs());
        let headers = headers("argoproj.io", "applications");
        let at = |h: &str| cells[headers.iter().position(|x| *x == h).expect(h)].clone();
        assert_eq!(at("SYNC"), "OutOfSync");
        assert_eq!(at("HEALTH"), "Degraded");
        // A full SHA is abbreviated; a chart version is not.
        assert_eq!(at("REVISION"), "53e28ff");
        assert_eq!(at("AUTO-SYNC"), "on");
        assert_eq!(status_idx, headers.iter().position(|x| *x == "SYNC"));
    }

    /// Most Applications are multi-source, and those record revisions under the
    /// plural field, so the column has to read it or it sits empty.
    #[test]
    fn argocd_revision_reads_the_multi_source_field() {
        let a = obj(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "Application",
            "metadata": {"name": "a"},
            "status": {"sync": {"status": "Synced",
                                "revisions": ["1.2.0", "9f7a301596ed7c2e9fcb4f3067425432c30d014e"]}}
        }));
        let (cells, _) = cells(&a, "argoproj.io", "applications", now_secs());
        let headers = headers("argoproj.io", "applications");
        let at = |h: &str| cells[headers.iter().position(|x| *x == h).expect(h)].clone();
        assert_eq!(at("REVISION"), "1.2.0");
    }

    /// Argo writes chart versions and branch names into the same field; only a
    /// full commit SHA may be shortened.
    #[test]
    fn argocd_revision_leaves_non_sha_revisions_intact() {
        let with = |rev: &str| {
            let a = obj(json!({
                "apiVersion": "argoproj.io/v1alpha1", "kind": "Application",
                "metadata": {"name": "a"},
                "status": {"sync": {"status": "Synced", "revision": rev}}
            }));
            let (cells, _) = cells(&a, "argoproj.io", "applications", now_secs());
            let headers = headers("argoproj.io", "applications");
            cells[headers.iter().position(|x| *x == "REVISION").unwrap()].clone()
        };
        assert_eq!(with("1.2.3"), "1.2.3");
        assert_eq!(with("HEAD"), "HEAD");
        assert_eq!(with("main"), "main");
    }

    #[test]
    fn argocd_applicationset_cells_read_status_generators_and_app_count() {
        let a = obj(json!({
            "apiVersion": "argoproj.io/v1alpha1", "kind": "ApplicationSet",
            "metadata": {"name": "team-a"},
            "spec": {"generators": [{"git": {}}, {"list": {}}]},
            "status": {
                "conditions": [{"type": "ResourcesUpToDate", "status": "True"}],
                "resources": [
                    {"name": "team-a-dev", "kind": "Application"},
                    {"name": "team-a-prod", "kind": "Application"}
                ]
            }
        }));
        let (cells, status_idx) = cells(&a, "argoproj.io", "applicationsets", now_secs());
        let headers = headers("argoproj.io", "applicationsets");
        let at = |h: &str| cells[headers.iter().position(|x| *x == h).expect(h)].clone();
        assert_eq!(at("STATUS"), "Synced");
        assert_eq!(at("GENERATORS"), "git, list");
        assert_eq!(at("APPS"), "2");
        assert_eq!(status_idx, headers.iter().position(|x| *x == "STATUS"));
    }

    #[test]
    fn curated_headers_and_cells_stay_aligned() {
        let o = obj(json!({
            "apiVersion": "v1",
            "kind": "Object",
            "metadata": {"name": "sample"}
        }));
        let kinds = [
            ("", "pods"),
            ("apps", "deployments"),
            ("apps", "replicasets"),
            ("apps", "statefulsets"),
            ("apps", "daemonsets"),
            ("", "services"),
            ("", "nodes"),
            ("", "namespaces"),
            ("", "configmaps"),
            ("", "secrets"),
            ("batch", "jobs"),
            ("batch", "cronjobs"),
            ("", "events"),
            ("autoscaling", "horizontalpodautoscalers"),
            ("", "persistentvolumeclaims"),
            ("", "persistentvolumes"),
            ("networking.k8s.io", "ingresses"),
            ("gateway.networking.k8s.io", "httproutes"),
            ("", "endpoints"),
            ("apiextensions.k8s.io", "customresourcedefinitions"),
            ("argoproj.io", "applications"),
            ("argoproj.io", "applicationsets"),
            ("kustomize.toolkit.fluxcd.io", "kustomizations"),
            ("helm.toolkit.fluxcd.io", "helmreleases"),
            ("source.toolkit.fluxcd.io", "gitrepositories"),
            ("source.toolkit.fluxcd.io", "helmrepositories"),
            ("source.toolkit.fluxcd.io", "ocirepositories"),
            ("source.toolkit.fluxcd.io", "buckets"),
            ("infra.contrib.fluxcd.io", "terraforms"),
            ("example.com", "widgets"),
        ];

        for (group, kind) in kinds {
            let headers = headers(group, kind);
            let (cells, status_idx) = cells(&o, group, kind, now_secs());
            assert_eq!(headers.len(), cells.len(), "{kind} column count");
            if let Some(idx) = status_idx {
                assert!(idx < cells.len(), "{kind} status index");
            }
        }
    }

    // ----- view specs (curated + user/printer columns + wide) --------------

    fn user_col(
        header: &str,
        pointer: &str,
        kind: crate::views::ColumnKind,
    ) -> crate::views::UserColumn {
        crate::views::UserColumn {
            header: header.into(),
            pointer: pointer.into(),
            fallback_pointers: Vec::new(),
            kind,
            wide: false,
            width: None,
            align: None,
            condition_match: crate::views::ConditionMatch::Type,
            condition_field: None,
            default: None,
            regex: None,
        }
    }

    fn view(columns: Vec<crate::views::UserColumn>, replace: bool) -> crate::views::View {
        crate::views::View {
            columns,
            replace,
            ..Default::default()
        }
    }

    #[test]
    fn spec_overlay_replaces_matching_headers_and_inserts_before_age() {
        use crate::views::ColumnKind;
        let v = view(
            vec![
                // Collides with the curated STATUS header: replaces in place.
                user_col("STATUS", "/status/phase", ColumnKind::Status),
                // New column: lands before the trailing AGE.
                user_col("NODE-IP", "/status/hostIP", ColumnKind::Text),
            ],
            false,
        );
        let spec = build_spec("", "pods", Some(&v), None, false);
        assert_eq!(
            spec.headers(),
            vec![
                "NAME", "READY", "STATUS", "RESTARTS", "NODE-IP", "AGE", "CPU", "MEM"
            ]
        );
        let o = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web"},
            "status": {"phase": "Running", "hostIP": "10.0.0.9"}
        }));
        let (cells, status_idx) = spec.cells(&o, now_secs());
        assert_eq!(cells[2], "Running");
        assert_eq!(cells[4], "10.0.0.9");
        assert_eq!(status_idx, Some(2));
    }

    #[test]
    fn spec_replace_swaps_out_curated_columns_entirely() {
        use crate::views::ColumnKind;
        let v = view(
            vec![
                user_col("NAME", "/metadata/name", ColumnKind::Text),
                user_col("PHASE", "/status/phase", ColumnKind::Text),
            ],
            true,
        );
        let spec = build_spec("", "pods", Some(&v), None, true);
        assert_eq!(spec.headers(), vec!["NAME", "PHASE", "CPU", "MEM"]);
    }

    #[test]
    fn spec_wide_mode_gates_wide_only_columns() {
        let narrow = build_spec("", "pods", None, None, false);
        assert_eq!(
            narrow.headers(),
            vec!["NAME", "READY", "STATUS", "RESTARTS", "AGE", "CPU", "MEM"]
        );
        let wide = build_spec("", "pods", None, None, true);
        assert_eq!(
            wide.headers(),
            vec![
                "NAME", "READY", "STATUS", "RESTARTS", "IP", "NODE", "AGE", "CPU", "MEM"
            ]
        );
    }

    #[test]
    fn spec_crd_fallback_applies_only_without_curated_or_user_view() {
        use crate::views::ColumnKind;
        let crd = view(
            vec![user_col("PHASE", "/status/phase", ColumnKind::Text)],
            false,
        );
        // Unknown kind: printer columns upgrade the NAME/AGE fallback.
        let spec = build_spec("example.com", "widgets", None, Some(&crd), false);
        assert_eq!(spec.headers(), vec!["NAME", "PHASE", "AGE"]);
        // Curated kind: printer columns never apply.
        let spec = build_spec("", "pods", None, Some(&crd), false);
        assert_eq!(
            spec.headers(),
            vec!["NAME", "READY", "STATUS", "RESTARTS", "AGE", "CPU", "MEM"]
        );
        // Explicit user view outranks printer columns.
        let user = view(
            vec![user_col("MINE", "/status/mine", ColumnKind::Text)],
            false,
        );
        let spec = build_spec("example.com", "widgets", Some(&user), Some(&crd), false);
        assert_eq!(spec.headers(), vec!["NAME", "MINE", "AGE"]);
        // A sort-only user view (no columns) still gets printer columns.
        let sort_only = crate::views::View {
            sort: Some(("PHASE".into(), false)),
            ..Default::default()
        };
        let spec = build_spec(
            "example.com",
            "widgets",
            Some(&sort_only),
            Some(&crd),
            false,
        );
        assert_eq!(spec.headers(), vec!["NAME", "PHASE", "AGE"]);
    }

    #[test]
    fn spec_sort_value_is_typed_for_user_columns() {
        use crate::views::{ColumnKind, SortValue};
        let v = view(
            vec![user_col("CPU", "/spec/cpu", ColumnKind::Quantity)],
            false,
        );
        let spec = build_spec("example.com", "widgets", Some(&v), None, false);
        let o = obj(json!({
            "apiVersion": "example.com/v1", "kind": "Widget",
            "metadata": {"name": "w"},
            "spec": {"cpu": "500m"}
        }));
        assert!(spec.is_user_column("CPU"));
        assert!(!spec.is_user_column("NAME"));
        match spec.sort_value(&o, "CPU", now_secs()).unwrap() {
            SortValue::Num(n) => assert_eq!(n, 0.5),
            SortValue::Text(t) => panic!("expected numeric sort, got '{t}'"),
        }
        assert!(spec.sort_value(&o, "MISSING", now_secs()).is_none());
    }

    #[test]
    fn curated_cell_borrows_existing_object_strings() {
        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "pod-a"},
            "status": {
                "podIP": "10.0.0.7",
                "containerStatuses": []
            }
        }));
        let spec = build_spec("", "pods", None, None, true);

        assert!(matches!(
            spec.cell_at(&pod, 0, now_secs()),
            Some(Cow::Borrowed("pod-a"))
        ));
        assert!(matches!(
            spec.cell_at(&pod, 4, now_secs()),
            Some(Cow::Borrowed("10.0.0.7"))
        ));
        assert!(matches!(
            spec.cell_at(&pod, 1, now_secs()),
            Some(Cow::Owned(_))
        ));
    }

    #[test]
    fn flux_ready_sorts_as_text_pod_ready_stays_numeric() {
        use crate::views::SortValue;
        let flux = |status: &str| {
            obj(json!({
                "apiVersion": "kustomize.toolkit.fluxcd.io/v1",
                "kind": "Kustomization",
                "metadata": {"name": "apps", "namespace": "flux-system"},
                "status": {"conditions": [{"type": "Ready", "status": status}]}
            }))
        };
        let spec = build_spec(
            "kustomize.toolkit.fluxcd.io",
            "kustomizations",
            None,
            None,
            false,
        );
        let ready =
            |status: &str| match spec.sort_value(&flux(status), "READY", now_secs()).unwrap() {
                SortValue::Text(t) => t,
                SortValue::Num(n) => panic!("flux READY must sort as text, got {n}"),
            };
        assert!(ready("False") < ready("True"));
        assert!(ready("True") < ready("Unknown"));

        let pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p"},
            "status": {"containerStatuses": [
                {"ready": true, "restartCount": 0, "state": {"running": {}}},
                {"ready": false, "restartCount": 0, "state": {"running": {}}}
            ]}
        }));
        let spec = build_spec("", "pods", None, None, false);
        match spec.sort_value(&pod, "READY", now_secs()).unwrap() {
            SortValue::Num(n) => assert_eq!(n, 1.0),
            SortValue::Text(t) => panic!("pod READY must sort numerically, got '{t}'"),
        }
    }

    #[test]
    fn pod_init_status_and_restart_counts_follow_initialization() {
        let mut pod = obj(json!({
            "apiVersion": "v1", "kind": "Pod", "metadata": {"name": "init"},
            "spec": {"containers": [{"name": "app"}],
                "initContainers": [{"name": "first"}, {"name": "second"}]},
            "status": {"phase": "Pending", "containerStatuses": [{"name": "app",
                "ready": false, "restartCount": 0, "state": {"waiting": {"reason": "PodInitializing"}}}],
                "initContainerStatuses": [
                    {"name": "first", "restartCount": 2, "state": {"terminated": {"exitCode": 0}}},
                    {"name": "second", "restartCount": 3, "state": {"running": {}}}]}
        }));
        assert_eq!(
            pod_summary(&pod),
            ("0/1".into(), "Init:1/2".into(), "5".into())
        );
        for (state, expected) in [
            (
                json!({"waiting": {"reason": "CrashLoopBackOff"}}),
                "Init:CrashLoopBackOff",
            ),
            (
                json!({"terminated": {"reason": "Error", "exitCode": 1}}),
                "Init:Error",
            ),
            (json!({"terminated": {"exitCode": 42}}), "Init:ExitCode:42"),
            (
                json!({"terminated": {"reason": "", "exitCode": 137, "signal": 9}}),
                "Init:Signal:9",
            ),
        ] {
            pod.data["status"]["initContainerStatuses"][1]["state"] = state;
            assert_eq!(pod_status(&pod), expected);
            assert_eq!(pod_restarts(&pod), 5);
        }
        pod.data["status"]["initContainerStatuses"][1]["state"] =
            json!({"terminated": {"exitCode": 0}});
        pod.data["status"]["phase"] = json!("Running");
        pod.data["status"]["containerStatuses"][0] = json!({"name": "app", "ready": true,
            "restartCount": 1, "state": {"running": {}}});
        assert_eq!(
            pod_summary(&pod),
            ("1/1".into(), "Running".into(), "1".into())
        );
        pod.data["status"]["initContainerStatuses"] = json!([]);
        assert_eq!(pod_status(&pod), "Running");
        pod.data["status"]["conditions"] = json!([{"type": "Initialized", "status": "True"}]);
        assert_eq!(pod_status(&pod), "Running");
    }

    #[test]
    fn pod_reason_and_termination_fallbacks_preserve_precedence() {
        let mut pod = obj(
            json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "reason"},
            "status": {"phase": "Failed", "reason": "Evicted"}}),
        );
        assert_eq!(pod_status(&pod), "Evicted");
        pod.data["status"]["reason"] = json!("");
        assert_eq!(pod_status(&pod), "Failed");
        pod.data["status"]["phase"] = json!("Pending");
        pod.data["status"]["conditions"] =
            json!([{"type": "PodScheduled", "status": "False", "reason": "SchedulingGated"}]);
        assert_eq!(pod_status(&pod), "SchedulingGated");
        for (terminated, expected) in [
            (json!({"exitCode": 42}), "ExitCode:42"),
            (json!({"reason": "", "exitCode": 42}), "ExitCode:42"),
            (json!({"signal": 9, "exitCode": 137}), "Signal:9"),
            (
                json!({"reason": "OOMKilled", "signal": 9, "exitCode": 137}),
                "OOMKilled",
            ),
        ] {
            pod.data["status"]["containerStatuses"] =
                json!([{"state": {"terminated": terminated}}]);
            assert_eq!(pod_status(&pod), expected);
        }
        pod.data["status"]["containerStatuses"] = json!([
            {"state": {"waiting": {"reason": "CrashLoopBackOff"}}},
            {"state": {"waiting": {"reason": "ContainerCreating"}}}
        ]);
        assert_eq!(pod_status(&pod), "CrashLoopBackOff");
        pod.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                "2026-09-07T00:00:00Z".parse().unwrap(),
            ));
        assert_eq!(pod_status(&pod), "Terminating");
    }
    #[test]
    fn absent_init_status_preserves_pod_and_scheduling_reasons() {
        for (status, expected) in [
            (json!({"phase": "Pending"}), "Pending"),
            (json!({"phase": "Failed", "reason": "Evicted"}), "Evicted"),
            (
                json!({"phase": "Pending", "conditions": [{"type": "PodScheduled",
                "status": "False", "reason": "SchedulingGated"}]}),
                "SchedulingGated",
            ),
        ] {
            let pod = obj(
                json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "pending"},
                "spec": {"containers": [{"name": "app"}], "initContainers": [{"name": "init"}]},
                "status": status}),
            );
            assert_eq!(pod_status(&pod), expected);
            assert_eq!(pod_restarts(&pod), 0);
        }
    }

    #[test]
    fn sidecar_startup_is_separate_from_readiness() {
        let mut pod = obj(
            json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "sidecar"},
            "spec": {"containers": [{"name": "app"}],
                "initContainers": [{"name": "proxy", "restartPolicy": "Always"}]},
            "status": {"phase": "Pending", "containerStatuses": [{"name": "app", "ready": false,
                "state": {"waiting": {"reason": "PodInitializing"}}}],
                "initContainerStatuses": [{"name": "proxy", "started": false, "ready": false,
                    "restartCount": 2, "state": {"running": {}}}]}}),
        );
        assert_eq!(
            pod_summary(&pod),
            ("0/2".into(), "Init:0/1".into(), "2".into())
        );
        pod.data["status"]["initContainerStatuses"][0]["started"] = json!(true);
        pod.data["status"]["phase"] = json!("Running");
        pod.data["status"]["containerStatuses"][0] = json!({"name": "app", "ready": true,
            "restartCount": 0, "state": {"running": {}}});
        assert_eq!(
            pod_summary(&pod),
            ("1/2".into(), "Running".into(), "2".into())
        );
        pod.data["status"]["initContainerStatuses"][0]["ready"] = json!(true);
        assert_eq!(
            pod_summary(&pod),
            ("2/2".into(), "Running".into(), "2".into())
        );
        // The Kubernetes printer skips successful terminations before checking
        // started. Keep that display rule separate from READY and cleanup.
        pod.data["status"]["initContainerStatuses"][0] = json!({"name": "proxy", "started": false,
            "ready": false, "restartCount": 2, "state": {"terminated": {"exitCode": 0}}});
        assert_eq!(
            pod_summary(&pod),
            ("1/2".into(), "Running".into(), "2".into())
        );
    }

    #[test]
    fn event_last_seen_uses_series_and_legacy_fallbacks() {
        let mut event = obj(json!({"apiVersion":"v1","kind":"Event",
            "metadata":{"name":"event","creationTimestamp":"2026-09-07T10:00:00Z"}}));
        let created = "2026-09-07T10:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_second();
        let recent = "2026-09-07T10:59:55Z";
        for field in [
            "lastTimestamp",
            "deprecatedLastTimestamp",
            "eventTime",
            "firstTimestamp",
            "deprecatedFirstTimestamp",
        ] {
            event.data = json!({field:recent});
            assert_eq!(
                event_last_seen_secs(&event),
                Some(created + 3595),
                "{field}"
            );
        }
        event.data =
            json!({"lastTimestamp":"2026-09-07T10:30:00Z", "series":{"lastObservedTime":recent}});
        assert_eq!(event_last_seen_secs(&event), Some(created + 3595));
        event.data = json!({"lastTimestamp":"invalid"});
        assert_eq!(event_last_seen_secs(&event), Some(created));
        event.metadata.creation_timestamp = None;
        assert_eq!(event_last_seen_secs(&event), None);
    }
}
