use super::*;

// ----- free helpers ------------------------------------------------------

pub(super) fn restart_patch(restarted_at: &str) -> Value {
    json!({
        "spec": { "template": { "metadata": { "annotations": {
            "kubectl.kubernetes.io/restartedAt": restarted_at
        }}}}
    })
}

pub(super) fn set_image_patch(plural: &str, container: &str, image: &str) -> Value {
    let containers = json!([{ "name": container, "image": image }]);
    if plural == "pods" {
        json!({ "spec": { "containers": containers } })
    } else {
        json!({ "spec": { "template": { "spec": { "containers": containers } } } })
    }
}

pub(super) fn chart_version_patch(version: &str) -> Value {
    json!({ "spec": { "chart": { "spec": { "version": version } } } })
}

pub(super) fn scale_patch(replicas: i32) -> Value {
    json!({ "spec": { "replicas": replicas } })
}

pub(super) fn suspend_patch(suspend: bool) -> Value {
    json!({ "spec": { "suspend": suspend } })
}

/// flux-operator suspend/resume, matching `flux-operator suspend|resume`:
/// the reconcile annotation pauses the loop, and resume also requests a
/// reconcile so the object catches up straight away.
pub(super) fn operator_suspend_patch(suspend: bool, requested_at: &str) -> Value {
    if suspend {
        json!({ "metadata": { "annotations": {
            "fluxcd.controlplane.io/reconcile": "disabled"
        }}})
    } else {
        json!({ "metadata": { "annotations": {
            "fluxcd.controlplane.io/reconcile": "enabled",
            "reconcile.fluxcd.io/requestedAt": requested_at
        }}})
    }
}

pub(super) fn reconcile_patch(requested_at: &str, force: bool) -> Value {
    let mut patch = json!({
        "metadata": { "annotations": { "reconcile.fluxcd.io/requestedAt": requested_at } }
    });
    if force {
        patch["metadata"]["annotations"]["reconcile.fluxcd.io/forceAt"] = requested_at.into();
    }
    patch
}

/// Annotation key for stashing an Application's `automated` block on suspend.
const ARGOCD_AUTOMATED_STASH: &str = "sofka.io/argocd-automated";

/// Annotation key for stashing an ApplicationSet's `applicationsSync` mode.
const ARGOCD_APPSYNC_STASH: &str = "sofka.io/argocd-applications-sync";

/// ArgoCD Application suspend/resume patch, built from the live object.
///
/// **Suspend** base64-encodes the current `spec.syncPolicy.automated` object
/// into an annotation, then removes the field — so `prune`, `selfHeal`, and
/// `allowEmpty` survive the round-trip. **Resume** decodes the annotation and
/// restores the original object, then removes the annotation. When the
/// annotation is absent (the Application was suspended by someone else), resume
/// falls back to an empty `automated: {}`.
pub(super) fn argocd_suspend_patch(obj: &DynamicObject, suspend: bool) -> Value {
    use base64::Engine;
    let existing_stash = obj
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ARGOCD_AUTOMATED_STASH));
    let mut patch = if suspend {
        let stash = obj
            .data
            .pointer("/spec/syncPolicy/automated")
            .filter(|v| !v.is_null())
            .map(|v| {
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_string(v).unwrap_or_default().as_bytes())
            });
        let mut patch = json!({"spec": {"syncPolicy": {"automated": null}}});
        if let Some(s) = stash {
            patch["metadata"]["annotations"][ARGOCD_AUTOMATED_STASH] = json!(s);
        }
        patch
    } else {
        match existing_stash {
            Some(s) => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(s)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .filter(|v| v.is_object());
                let mut patch =
                    json!({"metadata": {"annotations": {ARGOCD_AUTOMATED_STASH: null}}});
                patch["spec"]["syncPolicy"]["automated"] = decoded.unwrap_or_else(|| json!({}));
                patch
            }
            None => json!({"spec": {"syncPolicy": {"automated": {}}}}),
        }
    };
    if let Some(rv) = obj
        .metadata
        .resource_version
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        patch["metadata"]["resourceVersion"] = json!(rv);
    }
    patch
}

/// ArgoCD ApplicationSet suspend/resume patch, built from the live object.
///
/// ApplicationSet has no `automated` field — it uses `spec.syncPolicy.applicationsSync`
/// (a string: `sync`, `create-only`, `create-update`, `create-delete`). There is
/// no `none`/`disabled` mode, so suspend sets it to `create-only` (closest to
/// suspended — stops updates/deletes of existing child Applications). The
/// original value (or `null` when unset) is base64-stashed into an annotation
/// so resume restores it exactly without escalating unset policies to `"sync"`,
/// and re-suspending an already-stashed ApplicationSet keeps the original stash.
pub(super) fn argocd_appset_suspend_patch(obj: &DynamicObject, suspend: bool) -> Value {
    use base64::Engine;
    const SUSPEND_MODE: &str = "create-only";
    let existing_stash = obj
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ARGOCD_APPSYNC_STASH));
    let mut patch = if suspend {
        let mut patch = json!({
            "spec": {"syncPolicy": {"applicationsSync": SUSPEND_MODE}},
        });
        if existing_stash.is_none() {
            let current = obj
                .data
                .pointer("/spec/syncPolicy/applicationsSync")
                .and_then(Value::as_str)
                .map(|s| json!(s))
                .unwrap_or(Value::Null);
            let stash = base64::engine::general_purpose::STANDARD.encode(
                serde_json::to_string(&current)
                    .unwrap_or_default()
                    .as_bytes(),
            );
            patch["metadata"]["annotations"][ARGOCD_APPSYNC_STASH] = json!(stash);
        }
        patch
    } else {
        match existing_stash {
            Some(s) => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(s)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
                let restored = match decoded {
                    Some(Value::String(mode)) => json!(mode),
                    _ => Value::Null,
                };
                json!({
                    "spec": {"syncPolicy": {"applicationsSync": restored}},
                    "metadata": {"annotations": {ARGOCD_APPSYNC_STASH: null}}
                })
            }
            None => json!({"spec": {"syncPolicy": {"applicationsSync": null}}}),
        }
    };
    if let Some(rv) = obj
        .metadata
        .resource_version
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        patch["metadata"]["resourceVersion"] = json!(rv);
    }
    patch
}

/// Why [`argocd_sync_patch`] refuses an Application: the same text as Argo
/// CD's `ErrAnotherOperationInProgress`.
pub(super) const ARGOCD_OPERATION_IN_PROGRESS: &str = "another operation is already in progress";

/// ArgoCD sync patch, built from the live Application. Setting the top-level
/// `operation.sync` field triggers a manual sync — the same mechanism the
/// ArgoCD API server's `SyncApplication` endpoint uses. The controller fills
/// in the revision from `spec.source`, but it reads `syncOptions` and `retry`
/// only from `operation` (not `spec.syncPolicy`), so both are copied from
/// `spec.syncPolicy` just as `SyncApplication` does. `initiatedBy` names
/// sofka, so the Argo CD UI and `operationState` show who started the sync.
///
/// Like `SyncApplication`, it refuses while an operation is pending or
/// running instead of rewriting it. When the fetched object carries a
/// `metadata.resourceVersion`, it is pinned in the patch so Kubernetes rejects
/// the write with `409 Conflict` if the Application changed between GET and
/// PATCH, for example because someone else started a sync.
///
/// A manual sync never prunes unless the operation asks for it;
/// `syncPolicy.automated.prune` only applies to automated syncs.
pub(super) fn argocd_sync_patch(
    obj: &DynamicObject,
    prune: bool,
    resources: &[crate::argocd::ResourceRef],
) -> Result<Value, &'static str> {
    if crate::argocd::operation_requested(obj) {
        return Err(ARGOCD_OPERATION_IN_PROGRESS);
    }
    let mut sync = json!({ "prune": prune });
    if !resources.is_empty() {
        sync["resources"] = Value::Array(
            resources
                .iter()
                .map(crate::argocd::ResourceRef::to_sync_json)
                .collect(),
        );
    }
    if let Some(options) = obj
        .data
        .pointer("/spec/syncPolicy/syncOptions")
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
    {
        sync["syncOptions"] = options.clone();
    }

    let mut operation = json!({
        "initiatedBy": { "username": "sofka" },
        "sync": sync,
    });
    if let Some(retry) = obj
        .data
        .pointer("/spec/syncPolicy/retry")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        operation["retry"] = retry.clone();
    }

    let mut patch = json!({ "operation": operation });
    if let Some(rv) = obj
        .metadata
        .resource_version
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        patch["metadata"] = json!({ "resourceVersion": rv });
    }
    Ok(patch)
}

/// ArgoCD refresh patch, the same annotations Argo CD's own `RefreshApp`
/// writes. The application controller re-compares the Application against Git
/// when it sees `argocd.argoproj.io/refresh` (`normal` or `hard`; `hard` also
/// invalidates the repo-server manifest cache), then removes it. It removes
/// `refresh-timestamp` only while it still holds the value it read, so a
/// refresh sent during a reconcile is not dropped; controllers that predate
/// the timestamp ignore it.
pub(super) fn argocd_refresh_patch(hard: bool, now: &str) -> Value {
    let level = if hard { "hard" } else { "normal" };
    json!({ "metadata": { "annotations": {
        "argocd.argoproj.io/refresh": level,
        "argocd.argoproj.io/refresh-timestamp": now,
    } } })
}

pub(super) fn external_secret_refresh_patch(force_sync: &str) -> Value {
    json!({
        "metadata": { "annotations": { "force-sync": force_sync } }
    })
}

pub(super) fn node_unschedulable_patch(unschedulable: bool) -> Value {
    json!({ "spec": { "unschedulable": unschedulable } })
}

/// Whether a CSR already carries a final condition; the approval subresource
/// rejects a second decision, so these are skipped rather than sent.
pub(super) fn csr_decided(obj: &DynamicObject) -> bool {
    crate::columns::csr_condition_types(&obj.data)
        .any(|t| matches!(t, "Approved" | "Denied" | "Failed"))
}

/// The CSR with an `Approved`/`Denied` condition appended, as the whole-object
/// body the `approval` subresource replaces.
pub(super) fn csr_decision_body(
    obj: &DynamicObject,
    api_version: &str,
    kind: &str,
    approve: bool,
    now: &str,
) -> Value {
    let (kind_word, verb) = if approve {
        ("Approved", "approved")
    } else {
        ("Denied", "denied")
    };
    let mut body = match serde_json::to_value(obj) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    };
    body["apiVersion"] = json!(api_version);
    body["kind"] = json!(kind);
    if !body.get("status").is_some_and(Value::is_object) {
        body["status"] = json!({});
    }
    let conditions = &mut body["status"]["conditions"];
    if !conditions.is_array() {
        *conditions = json!([]);
    }
    if let Some(list) = conditions.as_array_mut() {
        list.push(json!({
            "type": kind_word,
            "status": "True",
            "reason": if approve { "SofkaApprove" } else { "SofkaDeny" },
            "message": format!("This CSR was {verb} by sofka."),
            "lastUpdateTime": now,
        }));
    }
    body
}

/// Whether approving `obj` hands out cluster access: a `client auth` cert
/// from the kube-apiserver-client signer.
fn csr_grants_cluster_access(obj: &DynamicObject) -> bool {
    obj.data.pointer("/spec/signerName").and_then(Value::as_str)
        == Some("kubernetes.io/kube-apiserver-client")
        && obj
            .data
            .pointer("/spec/usages")
            .and_then(Value::as_array)
            .is_some_and(|u| u.iter().any(|u| u.as_str() == Some("client auth")))
}

/// The warning for approving CSRs that grant cluster access, or `None`.
pub(super) fn csr_access_warning(approve: bool, objs: &[DynamicObject]) -> Option<String> {
    let risky = objs.iter().filter(|o| csr_grants_cluster_access(o)).count();
    (approve && risky > 0).then(|| {
        format!(
            "⚠ {risky} client auth cert(s) from kubernetes.io/kube-apiserver-client — approving grants cluster access"
        )
    })
}

/// The confirm text for approving or denying `objs`: the cluster-access
/// warning right under the heading, where a long bulk list cannot push it out
/// of view, then requester, signer and usages per CSR.
pub(super) fn csr_confirm_label(approve: bool, objs: &[DynamicObject]) -> String {
    let verb = if approve { "Approve" } else { "Deny" };
    let field = |o: &DynamicObject, path: &str| {
        o.data
            .pointer(path)
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string()
    };
    let name = |o: &DynamicObject| o.metadata.name.clone().unwrap_or_default();
    let mut label = match objs {
        [one] => format!("{verb} CSR {}?", name(one)),
        many => format!("{verb} {} CSRs?", many.len()),
    };
    if let Some(warning) = csr_access_warning(approve, objs) {
        label.push_str(&format!("\n\n{warning}"));
    }
    for o in objs {
        let usages = o
            .data
            .pointer("/spec/usages")
            .and_then(Value::as_array)
            .map(|u| {
                u.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| "-".into());
        label.push_str(&format!(
            "\n\n{}\n  requester: {}\n  signer: {}\n  usages: {usages}",
            name(o),
            field(o, "/spec/username"),
            field(o, "/spec/signerName"),
        ));
    }
    label
}

/// A Job manifest that runs `cj`'s jobTemplate immediately — what `kubectl
/// create job --from=cronjob/…` builds: the template's spec and labels, its
/// annotations plus `cronjob.kubernetes.io/instantiate: manual`, and a
/// non-controller owner reference back to the CronJob. `None` when `cj` has
/// no jobTemplate spec (not actually a CronJob).
pub(super) fn cronjob_manual_job(cj: &DynamicObject, suffix: &str) -> Option<Value> {
    let name = cj.metadata.name.clone()?;
    let spec = cj.data.pointer("/spec/jobTemplate/spec")?.clone();
    // Re-key non-object annotations (invalid, but cluster data is untrusted
    // and `Value`'s IndexMut panics on a type mismatch).
    let mut annotations = cj
        .data
        .pointer("/spec/jobTemplate/metadata/annotations")
        .filter(|a| a.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    annotations["cronjob.kubernetes.io/instantiate"] = json!("manual");
    let mut metadata = json!({
        "name": manual_job_name(&name, suffix),
        "annotations": annotations,
    });
    if let Some(ns) = &cj.metadata.namespace {
        metadata["namespace"] = json!(ns);
    }
    if let Some(labels) = cj.data.pointer("/spec/jobTemplate/metadata/labels") {
        metadata["labels"] = labels.clone();
    }
    if let Some(uid) = &cj.metadata.uid {
        metadata["ownerReferences"] = json!([{
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "name": name,
            "uid": uid,
        }]);
    }
    Some(json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": metadata,
        "spec": spec,
    }))
}

/// `<cronjob>-manual-<suffix>`, with the CronJob name truncated so the Job
/// name stays well under the 63-char label-value limit its pods inherit
/// (k9s truncates at 42 for the same reason).
pub(super) fn manual_job_name(cronjob: &str, suffix: &str) -> String {
    let base: String = cronjob.chars().take(42).collect();
    format!("{base}-manual-{suffix}")
}

/// Apply shared text editing actions.
pub(super) fn edit_action(action: Option<Action>, buf: &mut String) -> bool {
    match action {
        Some(Action::ClearLine) => buf.clear(),
        Some(Action::DeleteWord) => pop_word(buf),
        _ => return false,
    }
    true
}

/// Delete the trailing word: trailing whitespace first, then the run of
/// non-whitespace before it (readline's unix-word-rubout).
fn pop_word(buf: &mut String) {
    while buf.chars().next_back().is_some_and(char::is_whitespace) {
        buf.pop();
    }
    while buf.chars().next_back().is_some_and(|c| !c.is_whitespace()) {
        buf.pop();
    }
}

/// A compact journal label for a set of node names.
pub(super) fn node_targets_label(targets: &[String]) -> String {
    match targets {
        [] => "—".into(),
        [one] => one.clone(),
        many => format!("{} nodes", many.len()),
    }
}

/// Who reverts a manual change to `obj`: its Flux owner or Argo CD Application.
/// Argo's `app.kubernetes.io/instance` label is skipped: every Helm chart sets
/// it, so it alone does not mean Argo CD manages the workload.
pub(super) fn gitops_managed_by(obj: &DynamicObject) -> Option<String> {
    if let Some(flux) = flux_managed_by(obj) {
        return Some(flux);
    }
    let app = crate::argocd::owner_ref(obj)
        .filter(|r| r.exact)
        .map(|r| r.name)
        .or_else(|| {
            obj.metadata
                .labels
                .as_ref()?
                .get("argocd.argoproj.io/instance")
                .filter(|v| !v.is_empty())
                .cloned()
        })?;
    Some(format!("Argo CD Application {app}"))
}

/// What manages `obj`, if anything: its GitOps owner (Flux or Argo CD)
/// preferred, else its controller/owner reference. Used to warn that a delete
/// or edit will be recreated or reverted.
pub(super) fn managed_by(obj: &DynamicObject) -> Option<String> {
    if let Some(gitops) = gitops_managed_by(obj) {
        return Some(gitops);
    }
    let owners = obj.metadata.owner_references.as_ref()?;
    let owner = owners
        .iter()
        .find(|o| o.controller == Some(true))
        .or_else(|| owners.first())?;
    Some(format!("{}/{}", owner.kind, owner.name))
}

/// The Flux Kustomization/HelmRelease managing `obj`, from its toolkit labels.
/// Used to warn that an edit will be reverted on the next reconcile.
pub(super) fn flux_managed_by(obj: &DynamicObject) -> Option<String> {
    crate::gitops::owner_ref(obj).map(|r| format!("Flux {}/{}", r.kind, r.name))
}

pub(super) fn delete_confirm_label(
    kind_plural: &str,
    targets: &[(String, String)],
    force: bool,
    cascade: Cascade,
    managed: Option<&str>,
) -> String {
    let verb = if force { "Force delete" } else { "Delete" };
    // Background is the kubectl default, so only surface the unusual modes.
    let suffix = match cascade {
        Cascade::Background => "",
        Cascade::Foreground => " (cascade: foreground)",
        Cascade::Orphan => " (orphan dependents)",
    };
    // A managed target gets recreated straight after deletion — say so.
    let managed = managed.map(|m| format!("  {m}")).unwrap_or_default();
    if targets.len() == 1 {
        let (name, ns) = &targets[0];
        let where_ns = if ns.is_empty() {
            String::new()
        } else {
            format!(" in {ns}")
        };
        format!(
            "{verb} {} {name}{where_ns}{suffix}?{managed}",
            trim_s(kind_plural)
        )
    } else {
        format!("{verb} {} {}{suffix}?{managed}", targets.len(), kind_plural)
    }
}

pub(super) fn drainable_pod(pod: &Pod) -> bool {
    if pod
        .metadata
        .annotations
        .as_ref()
        .is_some_and(|a| a.contains_key("kubernetes.io/config.mirror"))
    {
        return false;
    }
    if super::drain::is_daemonset_pod(pod) {
        return false;
    }
    !matches!(
        pod.status
            .as_ref()
            .and_then(|status| status.phase.as_deref()),
        Some("Succeeded" | "Failed")
    )
}

/// Pick a version name to query a CRD's custom resources: the storage version
/// if flagged, else the first served version, else the first listed.
pub(super) fn crd_served_version(d: &Value) -> Option<String> {
    let versions = d.pointer("/spec/versions")?.as_array()?;
    let pick = versions
        .iter()
        .find(|v| v.get("storage").and_then(Value::as_bool) == Some(true))
        .or_else(|| {
            versions
                .iter()
                .find(|v| v.get("served").and_then(Value::as_bool) == Some(true))
        })
        .or_else(|| versions.first())?;
    pick.get("name").and_then(Value::as_str).map(String::from)
}

/// Build a complete workload selector or a Service's equality selector.
pub(super) fn label_selector(obj: &DynamicObject, field: &str) -> Option<String> {
    let value = obj.data.pointer("/spec/selector")?;
    if field == "matchLabels" {
        let selector: k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector =
            serde_json::from_value(value.clone()).ok()?;
        let selector = kube::core::Selector::try_from(selector).ok()?.to_string();
        return (!selector.is_empty()).then_some(selector);
    }
    let map = value.as_object()?;
    let mut parts: Vec<String> = map
        .iter()
        .map(|(key, value)| value.as_str().map(|value| format!("{key}={value}")))
        .collect::<Option<_>>()?;
    parts.sort();
    (!parts.is_empty()).then(|| parts.join(","))
}

/// The container kubectl would pick for `logs`/`exec`: the
/// `kubectl.kubernetes.io/default-container` annotation when it names a
/// container in the spec, otherwise the first container.
pub(super) fn default_container(obj: &DynamicObject) -> Option<String> {
    annotated_container(obj).or_else(|| {
        obj.data
            .pointer("/spec/containers/0/name")?
            .as_str()
            .map(str::to_owned)
    })
}

/// The `kubectl.kubernetes.io/default-container` annotation, only when it
/// names a container in the spec.
pub(super) fn annotated_container(obj: &DynamicObject) -> Option<String> {
    let containers = obj.data.pointer("/spec/containers")?.as_array()?;
    obj.metadata
        .annotations
        .as_ref()?
        .get("kubectl.kubernetes.io/default-container")
        .filter(|name| {
            containers
                .iter()
                .any(|c| c["name"].as_str() == Some(name.as_str()))
        })
        .cloned()
}

pub(super) fn container_names(obj: &DynamicObject) -> Vec<String> {
    let mut names = Vec::new();
    for key in ["containers", "initContainers", "ephemeralContainers"] {
        if let Some(arr) = obj
            .data
            .pointer(&format!("/spec/{key}"))
            .and_then(Value::as_array)
        {
            for c in arr {
                if let Some(n) = c.get("name").and_then(Value::as_str) {
                    names.push(n.to_string());
                }
            }
        }
    }
    names
}

/// Merge a drill-down selector with a filter selector into one comma-joined
/// Kubernetes selector (`None` when neither is set).
pub(super) fn join_selectors(a: &Option<String>, b: &Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a},{b}")),
        (Some(a), None) => Some(a.clone()),
        (None, Some(b)) => Some(b.clone()),
        (None, None) => None,
    }
}

/// Normalize a user-typed namespace argument: `all`, `*`, and `<all>` mean
/// "all namespaces" (the empty string internally).
pub(super) fn normalize_ns(ns: &str) -> String {
    let t = ns.trim();
    if t == "all" || t == "*" || t == "<all>" {
        String::new()
    } else {
        t.to_string()
    }
}

/// Trim a trailing plural "s" for breadcrumb labels (deployments -> deployment).
pub(super) fn trim_s(plural: &str) -> &str {
    plural.strip_suffix('s').unwrap_or(plural)
}

pub(super) fn xray_pool_plurals(root_kind: &str) -> &'static [&'static str] {
    match root_kind {
        "pod" => &[],
        "cronjob" => &["jobs", "pods"],
        "job" | "daemonset" | "replicaset" | "statefulset" => &["pods"],
        "deployment" => &["replicasets", "pods"],
        _ => &["replicasets", "pods"],
    }
}

impl App {
    pub fn flux_helmrelease_kind(&self) -> bool {
        self.kind.as_ref().is_some_and(|kind| {
            kind.ar.group == "helm.toolkit.fluxcd.io" && kind.ar.plural == "helmreleases"
        })
    }

    /// Whether a kind-specific action applies to the current kind. Plurals are
    /// not unique across API groups, so `helmreleases` only counts for Flux.
    pub(super) fn action_applies(&self, action: Action) -> bool {
        action.kinds().is_some_and(|kinds| {
            kinds.contains(&self.kind_plural.as_str())
                && (self.kind_plural != "helmreleases" || self.flux_helmrelease_kind())
        })
    }

    /// Whether the current kind supports the Flux suspend/resume menu (`t`).
    pub fn flux_suspendable(&self) -> bool {
        self.kind.as_ref().is_some_and(|kind| {
            matches!(
                (kind.ar.group.as_str(), kind.ar.plural.as_str()),
                ("kustomize.toolkit.fluxcd.io", "kustomizations")
                    | ("helm.toolkit.fluxcd.io", "helmreleases")
                    | (
                        "source.toolkit.fluxcd.io",
                        "gitrepositories"
                            | "helmrepositories"
                            | "helmcharts"
                            | "ocirepositories"
                            | "buckets"
                    )
                    | (
                        "image.toolkit.fluxcd.io",
                        "imagerepositories" | "imageupdateautomations"
                    )
                    | ("notification.toolkit.fluxcd.io", "alerts" | "receivers")
                    | (TOFU_CONTROLLER_GROUP, "terraforms")
            )
        }) || self.flux_operator_kind()
    }

    /// Whether the current kind is a flux-operator CRD with a reconcile loop.
    pub fn flux_operator_kind(&self) -> bool {
        self.kind.as_ref().is_some_and(|kind| {
            kind.ar.group == FLUX_OPERATOR_GROUP
                && matches!(
                    kind.ar.plural.as_str(),
                    "resourcesets" | "resourcesetinputproviders" | "fluxinstances"
                )
        })
    }

    /// Whether `kind` is an ArgoCD CRD (Application or ApplicationSet, group
    /// `argoproj.io`). The plurals are generic, so the group is checked too —
    /// only the real ArgoCD CRDs get the `t` menu.
    pub(super) fn is_argocd_kind(kind: &Kind) -> bool {
        matches!(kind.ar.plural.as_str(), "applications" | "applicationsets")
            && kind.ar.group == ARGOCD_GROUP
    }

    /// Whether `kind` is an ArgoCD Application (not ApplicationSet). Gates
    /// "Sync now", which patches the `operation` field — ApplicationSet has no
    /// such field.
    pub(super) fn is_argocd_app_kind(kind: &Kind) -> bool {
        kind.ar.plural == "applications" && kind.ar.group == ARGOCD_GROUP
    }

    /// Whether the current kind is an ArgoCD CRD (Application or
    /// ApplicationSet, group `argoproj.io`). The plurals are generic, so the
    /// group is checked too — only the real ArgoCD CRDs get the `t` menu.
    pub fn argocd_kind(&self) -> bool {
        self.kind.as_ref().is_some_and(Self::is_argocd_kind)
    }

    /// Whether the current kind is an ArgoCD Application (not ApplicationSet).
    /// Gates "Sync now", which patches the `operation` field — ApplicationSet
    /// has no such field.
    pub fn argocd_app_kind(&self) -> bool {
        self.kind.as_ref().is_some_and(Self::is_argocd_app_kind)
    }

    /// The kind targeted by the `t` action menu: an explicit override when
    /// opened from `:argocd`, otherwise the table's current kind.
    pub(super) fn action_menu_target_kind(&self) -> Option<&Kind> {
        self.action_menu_kind.as_ref().or(self.kind.as_ref())
    }

    /// Title prefix for the `t` action menu popup.
    pub fn action_menu_subject(&self) -> &'static str {
        let kind = self.action_menu_target_kind();
        if kind.is_some_and(|k| k.ar.plural == "cronjobs") {
            "CronJob"
        } else if kind.is_some_and(Self::is_argocd_kind) {
            "ArgoCD"
        } else {
            "Flux"
        }
    }

    /// Whether the current kind is CronJobs, which get their own `t` menu
    /// (trigger/suspend/resume).
    pub fn cronjob_kind(&self) -> bool {
        self.kind_plural == "cronjobs"
    }

    /// The items shown in the `t` action menu for the target kind, or the
    /// selective-sync menu opened with `s` in `:argocd`.
    pub fn action_menu_items(&self) -> &'static [&'static str] {
        if !self.action_menu_selective.is_empty() {
            return ARGOCD_SELECTIVE_MENU_ITEMS;
        }
        let kind = self.action_menu_target_kind();
        if kind.is_some_and(|k| k.ar.plural == "cronjobs") {
            CRONJOB_MENU_ITEMS
        } else if kind.is_some_and(Self::is_argocd_app_kind) {
            ARGOCD_MENU_ITEMS
        } else if kind.is_some_and(Self::is_argocd_kind) {
            ARGOCD_APPSET_MENU_ITEMS
        } else if kind.is_some_and(|kind| {
            matches!(
                (kind.ar.group.as_str(), kind.ar.plural.as_str()),
                ("helm.toolkit.fluxcd.io", "helmreleases")
                    | (
                        FLUX_OPERATOR_GROUP,
                        "resourcesetinputproviders" | "fluxinstances"
                    )
            )
        }) {
            FLUX_FORCE_MENU_ITEMS
        } else {
            FLUX_MENU_ITEMS
        }
    }

    /// Whether the current kind is an External Secrets resource that honours
    /// the force-sync annotation (`r`).
    pub fn external_secret_kind(&self) -> bool {
        EXTERNAL_SECRET_KINDS.contains(&self.kind_plural.as_str())
    }
}

/// Move a list selection one step, clamped to `[0, len)`. Shared by every
/// modal picker (namespaces, contexts, containers, set-image, xray).
pub(super) fn list_step(state: &mut ListState, len: usize, down: bool) {
    if len == 0 {
        return;
    }
    let i = state.selected().unwrap_or(0);
    let next = if down {
        (i + 1).min(len - 1)
    } else {
        i.saturating_sub(1)
    };
    state.select(Some(next));
}

/// `j`/`k` in a findings view: scroll through the selected finding while it
/// has rows outside the list, then move to the next finding. Moving up onto a
/// tall finding lands on its last rows, so stepping back retraces the same rows.
pub(super) fn findings_step(
    state: &mut ListState,
    findings: &[crate::explain::Finding],
    scroll: &mut FindingsScroll,
    down: bool,
) {
    if let Some(i) = state.selected() {
        let skip = scroll.skip_for(Some(i), findings);
        if down && skip < scroll.max_skip(i) {
            scroll.set(i, findings, skip + 1);
            return;
        }
        if !down && skip > 0 {
            scroll.set(i, findings, skip - 1);
            return;
        }
    }
    let before = state.selected();
    list_step(state, findings.len(), down);
    match state.selected() {
        Some(j) if state.selected() != before => {
            let skip = if down { 0 } else { scroll.max_skip(j) };
            scroll.set(j, findings, skip);
        }
        _ => {}
    }
}

pub(super) fn list_page(state: &mut ListState, len: usize, rows: usize, down: bool) {
    if len == 0 {
        return;
    }
    let i = state.selected().unwrap_or(0);
    let page = rows.max(1);
    let next = if down {
        i.saturating_add(page).min(len - 1)
    } else {
        i.saturating_sub(page)
    };
    state.select(Some(next));
}

/// Maximum raw clipboard payload for OSC 52 (`74_994` raw bytes = `99_992`
/// base64 bytes, so `\x1b]52;c;<b64>\x07` stays within the 100 KB terminal
/// OSC limit).
pub(super) const OSC52_MAX_BYTES: usize = 74_994;

const CLIPBOARD_TOOL_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(not(test))]
const BROWSER_OPEN_TIMEOUT: Duration = Duration::from_secs(2);

/// Outcome of a background clipboard write. When local OS tools are unavailable
/// and OSC 52 is used, the escape sequence is returned to the main loop via
/// `Msg::ClipboardCopied` instead of writing concurrently to `/dev/tty`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ClipboardOutcome {
    pub copied: bool,
    pub osc52: Option<String>,
}

pub(super) fn should_use_clip_exe(is_windows: bool, wsl_interop: bool, wsl_distro: bool) -> bool {
    is_windows || wsl_interop || wsl_distro
}

/// Copy text to the system clipboard via the first available OS tool, falling
/// back to an OSC 52 sequence for the main terminal loop when local clipboard
/// tools are absent.
pub(super) fn copy_to_clipboard(text: &str) -> ClipboardOutcome {
    if should_use_clip_exe(
        cfg!(windows),
        std::env::var_os("WSL_INTEROP").is_some(),
        std::env::var_os("WSL_DISTRO_NAME").is_some(),
    ) {
        // Use a BOM and UTF-16LE so clip.exe does not use the Windows code page.
        let input: Vec<u8> = std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        if copy_with_tool("clip.exe", &[], &input) {
            return ClipboardOutcome {
                copied: true,
                osc52: None,
            };
        }
    }
    let candidates: &[(&str, &[&str])] = &[
        ("pbcopy", &[]),
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (cmd, args) in candidates {
        if copy_with_tool(cmd, args, text.as_bytes()) {
            return ClipboardOutcome {
                copied: true,
                osc52: None,
            };
        }
    }
    match try_osc52_sequence(text) {
        Some(seq) => ClipboardOutcome {
            copied: true,
            osc52: Some(seq),
        },
        None => ClipboardOutcome::default(),
    }
}

/// Validate that `url` is a strict `http://` or `https://` URL with a valid
/// host/port and no control characters, bidi controls, or userinfo, and
/// percent-encode RFC 3986-disallowed characters (such as spaces, quotes,
/// braces, pipes, or backslashes in Kibana/Grafana/JSON query templates) in
/// the path/query/fragment before passing the argument to an OS URL opener.
pub(super) fn prepare_browser_url(url: &str) -> Option<String> {
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("http://") {
        ("http://", rest)
    } else {
        ("https://", url.strip_prefix("https://")?)
    };
    if url
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return None;
    }
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty()
        || authority.contains(['@', ';', ','])
        || authority.chars().any(char::is_whitespace)
    {
        return None;
    }
    let valid_port = |port: &str| {
        !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
    };
    if let Some(after_open) = authority.strip_prefix('[') {
        let (ipv6, port_part) = after_open.split_once(']')?;
        if ipv6.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        if !port_part.is_empty() && !port_part.strip_prefix(':').is_some_and(valid_port) {
            return None;
        }
    } else {
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if let Some(port) = port
            && !valid_port(port)
        {
            return None;
        }
        if host.is_empty()
            || host.starts_with(['-', '.'])
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        {
            return None;
        }
    }

    let mut out = String::with_capacity(url.len());
    out.push_str(scheme);
    out.push_str(authority);
    encode_browser_url_tail(tail, &mut out);
    Some(out)
}

/// Percent-encode bytes outside the RFC 3986 path/query/fragment character set
/// while preserving valid percent-escapes (`%XX`) and RFC 3986 delimiters
/// (`unreserved`, `sub-delims` including `'`, `:`, `@`, `/`, `?`, `#`).
fn encode_browser_url_tail(tail: &str, out: &mut String) {
    use std::fmt::Write as _;

    let bytes = tail.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            out.push('%');
            out.push(bytes[i + 1] as char);
            out.push(bytes[i + 2] as char);
            i += 3;
            continue;
        }
        if is_rfc3986_tail_byte(b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        i += 1;
    }
}

fn is_rfc3986_tail_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'/'
                | b'?'
                | b'#'
        )
}

#[cfg(test)]
pub(super) fn valid_browser_url(url: &str) -> bool {
    prepare_browser_url(url).is_some()
}

/// Open `url` with the desktop's opener without blocking the UI thread. Over
/// SSH the opener would run on the remote host, so this reports `false` there.
#[cfg(not(test))]
pub(super) async fn open_in_browser_async(url: &str) -> bool {
    use std::process::Stdio;

    let Some(safe_url) = prepare_browser_url(url) else {
        return false;
    };
    if std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return false;
    }
    let mut command = if cfg!(target_os = "macos") {
        tokio::process::Command::new("open")
    } else if cfg!(windows) {
        // `cmd /c start` would split the URL at `&`.
        let mut command = tokio::process::Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        tokio::process::Command::new("xdg-open")
    };
    let Ok(mut child) = command
        .arg(&safe_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    match tokio::time::timeout(BROWSER_OPEN_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => status.success(),
        Ok(Err(_)) => false,
        // Some desktop openers (e.g. `xdg-open` launching a new browser) stay
        // alive until the browser closes; reap asynchronously without killing
        // the browser or wedging the task.
        Err(_) => {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            true
        }
    }
}

fn copy_with_tool(cmd: &str, args: &[&str], input: &[u8]) -> bool {
    copy_with_tool_timeout(cmd, args, input, CLIPBOARD_TOOL_TIMEOUT)
}

pub(super) fn copy_with_tool_timeout(
    cmd: &str,
    args: &[&str],
    input: &[u8],
    timeout: Duration,
) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let Ok(mut child) = Command::new(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    };
    // Write stdin on a helper thread so a clipboard tool that stops reading
    // cannot block the caller past `timeout`. Killing `child` on timeout
    // closes the read end of the pipe and unblocks `write_all` with EPIPE.
    let (wrote_tx, wrote_rx) = std::sync::mpsc::sync_channel(1);
    let payload = input.to_vec();
    if std::thread::Builder::new()
        .name("sofka-clipboard-stdin".into())
        .spawn(move || {
            let ok = stdin.write_all(&payload).is_ok();
            drop(stdin);
            let _ = wrote_tx.send(ok);
        })
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }

    let deadline = Instant::now() + timeout;
    let mut poll_ms = 1u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                let wait = Duration::from_millis(poll_ms).min(deadline - now);
                std::thread::sleep(wait);
                poll_ms = (poll_ms * 2).min(10);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let Some(status) = status else {
        return false;
    };
    let wrote = wrote_rx
        .recv_timeout(Duration::from_millis(100))
        .unwrap_or(false);
    wrote && status.success()
}

pub(super) fn try_osc52_sequence(text: &str) -> Option<String> {
    if text.len() > OSC52_MAX_BYTES {
        return None;
    }
    Some(osc52_sequence(text))
}

pub(super) fn osc52_sequence(text: &str) -> String {
    use base64::Engine;

    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{encoded}\x07")
}

pub(super) async fn send_log_batch(
    tx: &Sender<Msg>,
    generation: u64,
    batch: &mut Vec<String>,
) -> bool {
    if batch.is_empty() {
        return true;
    }
    let lines = std::mem::take(batch);
    tx.send(Msg::LogLines { generation, lines }).await.is_ok()
}

pub(super) async fn send_event_snapshot(
    tx: &Sender<Msg>,
    generation: u64,
    title: &str,
    items: &HashMap<String, DynamicObject>,
    events_v1: bool,
) -> bool {
    tx.send(Msg::Events {
        generation,
        title: title.to_string(),
        lines: event_document(items.values(), events_v1),
    })
    .await
    .is_ok()
}

pub(super) fn format_event_lines<'a, I>(events: I, events_v1: bool) -> Vec<String>
where
    I: IntoIterator<Item = &'a DynamicObject>,
{
    event_document(events, events_v1)
        .into_iter()
        .map(|line| line.text)
        .collect()
}

/// The events document, newest first, with each row marked by whether its
/// Event is `Normal`.
pub(super) fn event_document<'a, I>(events: I, events_v1: bool) -> Vec<EventLine>
where
    I: IntoIterator<Item = &'a DynamicObject>,
{
    let mut rows: Vec<(String, EventLine)> = events
        .into_iter()
        .map(|event| {
            let seen = event_time(event, events_v1);
            let line = EventLine {
                text: event_line(event, events_v1, &seen),
                normal: svalue(&event.data, &["type"]).as_deref() == Some("Normal"),
            };
            (seen, line)
        })
        .collect();
    // Unstable: the comparator orders on the time and the whole line, and a
    // line includes the type, so a tie means the two rows are
    // indistinguishable.
    rows.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.text.cmp(&b.1.text)));

    let mut lines = vec![EventLine::status(format!(
        "{:<20} {:<8} {:<24} {:>5} {}",
        "LAST SEEN", "TYPE", "REASON", "COUNT", "MESSAGE"
    ))];
    if rows.is_empty() {
        lines.push(EventLine::status("(no events)"));
    } else {
        lines.extend(rows.into_iter().map(|(_, line)| line));
    }
    lines
}

pub(super) fn event_line(event: &DynamicObject, events_v1: bool, seen: &str) -> String {
    let typ = svalue(&event.data, &["type"]).unwrap_or_default();
    let reason = svalue(&event.data, &["reason"]).unwrap_or_default();
    let count = event_count(event, events_v1);
    let message = if events_v1 {
        svalue(&event.data, &["note"])
            .or_else(|| svalue(&event.data, &["message"]))
            .unwrap_or_default()
    } else {
        svalue(&event.data, &["message"])
            .or_else(|| svalue(&event.data, &["note"]))
            .unwrap_or_default()
    };
    format!(
        "{:<20} {:<8} {:<24} {:>5} {}",
        compact_event_time(seen),
        typ,
        reason,
        count,
        message.replace('\n', " ")
    )
}

pub(super) fn event_count(event: &DynamicObject, events_v1: bool) -> i64 {
    if events_v1 {
        ivalue(&event.data, &["series", "count"])
            .or_else(|| ivalue(&event.data, &["deprecatedCount"]))
            .unwrap_or(1)
    } else {
        ivalue(&event.data, &["count"]).unwrap_or(1)
    }
}

pub(super) fn event_time(event: &DynamicObject, events_v1: bool) -> String {
    let data = &event.data;
    let value = if events_v1 {
        svalue(data, &["series", "lastObservedTime"])
            .or_else(|| svalue(data, &["eventTime"]))
            .or_else(|| svalue(data, &["deprecatedLastTimestamp"]))
            .or_else(|| svalue(data, &["deprecatedFirstTimestamp"]))
    } else {
        svalue(data, &["lastTimestamp"])
            .or_else(|| svalue(data, &["eventTime"]))
            .or_else(|| svalue(data, &["firstTimestamp"]))
    };
    value
        .or_else(|| {
            event
                .metadata
                .creation_timestamp
                .as_ref()
                .map(|ts| ts.0.to_string())
        })
        .unwrap_or_default()
}

pub(super) fn compact_event_time(raw: &str) -> String {
    let trimmed = raw.trim_end_matches('Z');
    if let Some((date, time)) = trimmed.split_once('T') {
        let time = time.split('.').next().unwrap_or(time);
        format!("{date} {time}")
    } else {
        raw.to_string()
    }
}

pub(super) fn svalue(v: &Value, path: &[&str]) -> Option<String> {
    let mut cur = v;
    for p in path {
        cur = cur.get(p)?;
    }
    cur.as_str().map(String::from)
}

pub(super) fn ivalue(v: &Value, path: &[&str]) -> Option<i64> {
    let mut cur = v;
    for p in path {
        cur = cur.get(p)?;
    }
    cur.as_i64()
}

/// Recursively flatten an object and its owned children into xray rows.
/// Guards against cyclic `ownerReferences` and pathological depths.
pub(super) fn emit_xray(
    kind: &str,
    obj: &DynamicObject,
    depth: usize,
    children: &std::collections::HashMap<String, Vec<(String, DynamicObject)>>,
    items: &mut Vec<XrayItem>,
) {
    let mut active = HashSet::new();
    emit_xray_inner(kind, obj, depth, children, &mut active, items);
}

fn emit_xray_inner<'a>(
    kind: &str,
    obj: &'a DynamicObject,
    depth: usize,
    children: &'a std::collections::HashMap<String, Vec<(String, DynamicObject)>>,
    active: &mut HashSet<&'a str>,
    items: &mut Vec<XrayItem>,
) {
    const MAX_XRAY_DEPTH: usize = 64;
    const MAX_XRAY_ITEMS: usize = 10_000;
    if depth > MAX_XRAY_DEPTH || items.len() >= MAX_XRAY_ITEMS {
        return;
    }
    let uid = obj.metadata.uid.as_deref();
    if let Some(uid) = uid
        && !active.insert(uid)
    {
        return;
    }

    let name = obj.metadata.name.clone().unwrap_or_default();
    let ns = obj.metadata.namespace.clone().unwrap_or_default();
    items.push(XrayItem {
        depth,
        kind: kind.to_string(),
        name: name.clone(),
        ns: ns.clone(),
        status: xray_status(kind, obj),
        container: None,
        pod: (kind == "pod").then(|| Box::new(obj.clone())),
    });

    if let Some(uid) = uid
        && let Some(kids) = children.get(uid)
    {
        for (clabel, cobj) in kids {
            if items.len() >= MAX_XRAY_ITEMS {
                break;
            }
            emit_xray_inner(clabel, cobj, depth + 1, children, active, items);
        }
    }

    // Pods expand into their containers as leaves.
    if kind == "pod" {
        for c in container_names(obj) {
            if items.len() >= MAX_XRAY_ITEMS {
                break;
            }
            items.push(XrayItem {
                depth: depth + 1,
                kind: "container".into(),
                name: name.clone(),
                ns: ns.clone(),
                status: String::new(),
                container: Some(c),
                pod: None,
            });
        }
    }

    if let Some(uid) = uid {
        active.remove(uid);
    }
}

pub(super) fn xray_status(kind: &str, o: &DynamicObject) -> String {
    match kind {
        "pod" => phase(o),
        "job" => format!(
            "{}/{}",
            o.data
                .pointer("/status/succeeded")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            o.data
                .pointer("/spec/completions")
                .and_then(Value::as_i64)
                .unwrap_or(1)
                .max(1),
        ),
        "cronjob" => format!(
            "active {}",
            o.data
                .pointer("/status/active")
                .and_then(Value::as_array)
                .map_or(0, |items| items.len()),
        ),
        "deployment" | "replicaset" | "statefulset" => format!(
            "{}/{}",
            o.data
                .pointer("/status/readyReplicas")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            o.data
                .pointer("/spec/replicas")
                .and_then(Value::as_i64)
                .unwrap_or(1),
        ),
        "daemonset" => format!(
            "{}/{}",
            o.data
                .pointer("/status/numberReady")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            o.data
                .pointer("/status/desiredNumberScheduled")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        ),
        _ => String::new(),
    }
}

/// List all objects of a kind (namespaced to `ns` when applicable).
pub(super) async fn list_kind(
    client: &Client,
    ar: &ApiResource,
    namespaced: bool,
    ns: &str,
) -> Result<Vec<DynamicObject>, String> {
    let api = crate::k8s::dynamic_api(client.clone(), ar, namespaced, ns);
    api.list(&ListParams::default())
        .await
        .map(|l| l.items)
        .map_err(|e| format!("listing {}: {e}", ar.plural))
}

/// [`list_kind`], degrading a failure to an empty list while recording why in
/// `warn` (first error wins). For read paths that aggregate several kinds:
/// a denied or failed list must surface as "couldn't look", never render as a
/// confident zero.
pub(super) async fn list_or_warn(
    client: &Client,
    ar: &ApiResource,
    namespaced: bool,
    ns: &str,
    warn: &mut Option<String>,
) -> Vec<DynamicObject> {
    match list_kind(client, ar, namespaced, ns).await {
        Ok(items) => items,
        Err(e) => {
            warn.get_or_insert(e);
            Vec::new()
        }
    }
}

/// Read the same resource instance before a health report gathers its evidence.
pub(super) async fn report_source(
    client: &Client,
    ar: &ApiResource,
    namespaced: bool,
    source: &DynamicObject,
) -> Result<DynamicObject, String> {
    let name = source
        .metadata
        .name
        .as_deref()
        .ok_or("resource name is missing")?;
    let ns = if namespaced {
        source
            .metadata
            .namespace
            .as_deref()
            .ok_or("resource namespace is missing")?
    } else {
        ""
    };
    let api = crate::k8s::dynamic_api(client.clone(), ar, namespaced, ns);
    let fresh = api
        .get(name)
        .await
        .map_err(|error| format!("reading {}/{name}: {error}", ar.plural))?;
    if source.metadata.uid.is_some() && source.metadata.uid != fresh.metadata.uid {
        return Err(format!(
            "{}/{name} was replaced; return to the table and select the new resource",
            ar.plural
        ));
    }
    Ok(fresh)
}

pub(super) fn report_result(
    result: Result<(DynamicObject, Vec<crate::explain::Finding>), String>,
) -> (Option<Box<DynamicObject>>, Vec<crate::explain::Finding>) {
    match result {
        Ok((source, findings)) => (Some(Box::new(source)), findings),
        Err(error) => {
            let mut findings = Vec::new();
            prepend_warn_finding(&mut findings, Some(error));
            (None, findings)
        }
    }
}

/// Prepend an "evidence incomplete" warning to a findings list when one of
/// the gather reads failed — the analysis below it saw only partial data.
pub(super) fn prepend_warn_finding(
    findings: &mut Vec<crate::explain::Finding>,
    warn: Option<String>,
) {
    if let Some(w) = warn {
        findings.insert(
            0,
            crate::explain::Finding {
                indent: 0,
                level: crate::explain::Level::Warn,
                text: format!("evidence incomplete — {w}"),
                target: None,
            },
        );
    }
}

pub(super) fn phase(o: &DynamicObject) -> String {
    o.data
        .pointer("/status/phase")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub(super) fn node_ready(o: &DynamicObject) -> bool {
    o.data
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .map(|conds| {
            conds.iter().any(|c| {
                c.get("type").and_then(Value::as_str) == Some("Ready")
                    && c.get("status").and_then(Value::as_str) == Some("True")
            })
        })
        .unwrap_or(false)
}

/// True when the two integer pointers are equal and non-zero (e.g. ready == desired).
pub(super) fn ready_eq(o: &DynamicObject, ready_ptr: &str, want_ptr: &str) -> bool {
    let r = o
        .data
        .pointer(ready_ptr)
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let w = o
        .data
        .pointer(want_ptr)
        .and_then(Value::as_i64)
        .unwrap_or(0);
    w > 0 && r >= w
}

/// Extract (cpu millicores, memory bytes) from a metrics-API object.
pub(super) fn usage_of(obj: &DynamicObject, is_node: bool) -> (i64, i64) {
    use crate::columns::{parse_cpu_milli, parse_mem_bytes};
    if is_node {
        let cpu = obj
            .data
            .pointer("/usage/cpu")
            .and_then(Value::as_str)
            .map(parse_cpu_milli)
            .unwrap_or(0);
        let mem = obj
            .data
            .pointer("/usage/memory")
            .and_then(Value::as_str)
            .map(parse_mem_bytes)
            .unwrap_or(0);
        (cpu, mem)
    } else {
        let mut cpu = 0;
        let mut mem = 0;
        if let Some(cs) = obj.data.pointer("/containers").and_then(Value::as_array) {
            for c in cs {
                if let Some(s) = c.pointer("/usage/cpu").and_then(Value::as_str) {
                    cpu += parse_cpu_milli(s);
                }
                if let Some(s) = c.pointer("/usage/memory").and_then(Value::as_str) {
                    mem += parse_mem_bytes(s);
                }
            }
        }
        (cpu, mem)
    }
}

/// Extract each container's (CPU millicores, memory bytes) from a PodMetrics
/// object. Malformed or missing quantities degrade to zero through the shared
/// quantity parsers, matching the existing pod-total behavior.
pub(super) fn container_usage_of(obj: &DynamicObject) -> Vec<(String, (i64, i64))> {
    use crate::columns::{parse_cpu_milli, parse_mem_bytes};
    obj.data
        .pointer("/containers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|container| {
            let name = container.get("name")?.as_str()?.to_string();
            let cpu = container
                .pointer("/usage/cpu")
                .and_then(Value::as_str)
                .map(parse_cpu_milli)
                .unwrap_or(0);
            let memory = container
                .pointer("/usage/memory")
                .and_then(Value::as_str)
                .map(parse_mem_bytes)
                .unwrap_or(0);
            Some((name, (cpu, memory)))
        })
        .collect()
}

/// Extract each container's declared CPU/memory requests and limits from a Pod
/// spec, covering regular, init, and ephemeral containers so the map matches
/// [`container_names`]. Missing quantities stay `None` to keep "unset" distinct
/// from a real zero.
pub(super) fn container_resources_of(
    obj: &DynamicObject,
) -> Vec<(String, crate::columns::ContainerResources)> {
    let mut out = Vec::new();
    for key in ["containers", "initContainers", "ephemeralContainers"] {
        let Some(arr) = obj
            .data
            .pointer(&format!("/spec/{key}"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for c in arr {
            if let Some(name) = c.get("name").and_then(Value::as_str) {
                out.push((name.to_string(), single_container_resources(c)));
            }
        }
    }
    out
}

/// Kubernetes QoS class for a pod. Prefers the authoritative
/// `status.qosClass` set by the API server; when absent (e.g. a not-yet-
/// scheduled pod), derives it from regular-container requests and limits.
/// Returns an empty string only when there is no pod spec to reason about.
pub(super) fn qos_class(obj: &DynamicObject) -> String {
    if let Some(q) = obj
        .data
        .pointer("/status/qosClass")
        .and_then(Value::as_str)
        .filter(|q| !q.is_empty())
    {
        return q.to_string();
    }

    let Some(containers) = obj
        .data
        .pointer("/spec/containers")
        .and_then(Value::as_array)
    else {
        return String::new();
    };
    if containers.is_empty() {
        return String::new();
    }

    let mut any_set = false;
    let mut guaranteed = true;
    for c in containers {
        use crate::columns::ContainerResources;
        let ContainerResources {
            cpu_request,
            cpu_limit,
            mem_request,
            mem_limit,
        } = single_container_resources(c);
        if cpu_request.is_some()
            || cpu_limit.is_some()
            || mem_request.is_some()
            || mem_limit.is_some()
        {
            any_set = true;
        }
        // Guaranteed requires every resource to have request == limit > 0.
        let matched = |req: Option<i64>, lim: Option<i64>| matches!((req, lim), (Some(r), Some(l)) if r == l && r > 0);
        if !(matched(cpu_request, cpu_limit) && matched(mem_request, mem_limit)) {
            guaranteed = false;
        }
    }

    if !any_set {
        "BestEffort".into()
    } else if guaranteed {
        "Guaranteed".into()
    } else {
        "Burstable".into()
    }
}

/// Parse one container's `resources` block. Shared by [`qos_class`]'s fallback
/// computation.
fn single_container_resources(c: &Value) -> crate::columns::ContainerResources {
    use crate::columns::{ContainerResources, parse_cpu_milli, parse_mem_bytes};
    let q = |section: &str, resource: &str, parse: fn(&str) -> i64| {
        c.pointer(&format!("/resources/{section}/{resource}"))
            .and_then(Value::as_str)
            .map(parse)
    };
    ContainerResources {
        cpu_request: q("requests", "cpu", parse_cpu_milli),
        cpu_limit: q("limits", "cpu", parse_cpu_milli),
        mem_request: q("requests", "memory", parse_mem_bytes),
        mem_limit: q("limits", "memory", parse_mem_bytes),
    }
}
