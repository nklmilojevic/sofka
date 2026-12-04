use std::collections::{HashMap, HashSet};

use futures_util::stream::{self, StreamExt};

use super::*;
use crate::explain::{EndpointSummary, ExtraEvidence, Listed, Lookup};

const MAX_EXPLAIN_REFS: usize = 16;
const MAX_EXPLAIN_CONCURRENCY: usize = 8;

/// Resolved API kinds that [`gather_evidence`] may query off-thread.
#[derive(Clone, Default)]
pub(super) struct ExplainKinds {
    pub pods: Option<Kind>,
    pub events: Option<Kind>,
    pub endpointslices: Option<Kind>,
    pub endpoints: Option<Kind>,
    pub services: Option<Kind>,
    pub secrets: Option<Kind>,
    pub ingressclasses: Option<Kind>,
    pub gateways: Option<Kind>,
    pub scale_targets: HashMap<(String, String), Kind>,
    pub issuers: HashMap<(String, String), Kind>,
    pub certificaterequests: Option<Kind>,
    pub orders: Option<Kind>,
    pub challenges: Option<Kind>,
    pub secretstores: Option<Kind>,
    pub clustersecretstores: Option<Kind>,
}

impl App {
    pub(super) fn explain_kinds(&self, obj: &DynamicObject) -> ExplainKinds {
        let mut scale_targets = HashMap::new();
        for (group, kind) in [
            ("apps", "Deployment"),
            ("apps", "StatefulSet"),
            ("apps", "ReplicaSet"),
            ("apps", "DaemonSet"),
            ("", "ReplicationController"),
        ] {
            if let Some(resolved) = self.cluster.resolve_in_group(kind, group) {
                scale_targets.insert((group.to_string(), kind.to_lowercase()), resolved);
            }
        }
        if let Some(tref) = crate::explain::hpa_scale_target_ref(obj)
            && let Some(resolved) = self.cluster.resolve_in_group(&tref.kind, &tref.group)
        {
            scale_targets.insert(
                (tref.group.to_lowercase(), tref.kind.to_lowercase()),
                resolved,
            );
        }

        let mut issuers = HashMap::new();
        for (group, kind) in [
            ("cert-manager.io", "Issuer"),
            ("cert-manager.io", "ClusterIssuer"),
        ] {
            if let Some(resolved) = self.cluster.resolve_in_group(kind, group) {
                issuers.insert((group.to_string(), kind.to_lowercase()), resolved);
            }
        }
        if let Some(iref) = crate::explain::cert_issuer_ref(obj)
            && let Some(resolved) = self.cluster.resolve_in_group(&iref.kind, &iref.group)
        {
            issuers.insert(
                (iref.group.to_lowercase(), iref.kind.to_lowercase()),
                resolved,
            );
        }

        ExplainKinds {
            pods: self.cluster.resolve("pods"),
            events: self.cluster.resolve("events"),
            endpointslices: self
                .cluster
                .resolve_in_group("EndpointSlice", "discovery.k8s.io"),
            endpoints: self.cluster.resolve_in_group("Endpoints", ""),
            services: self.cluster.resolve_in_group("Service", ""),
            secrets: self.cluster.resolve_in_group("Secret", ""),
            ingressclasses: self
                .cluster
                .resolve_in_group("IngressClass", "networking.k8s.io"),
            gateways: self
                .cluster
                .resolve_in_group("Gateway", "gateway.networking.k8s.io"),
            scale_targets,
            issuers,
            certificaterequests: self
                .cluster
                .resolve_in_group("CertificateRequest", "cert-manager.io"),
            orders: self
                .cluster
                .resolve_in_group("Order", "acme.cert-manager.io"),
            challenges: self
                .cluster
                .resolve_in_group("Challenge", "acme.cert-manager.io"),
            secretstores: self
                .cluster
                .resolve_in_group("SecretStore", "external-secrets.io"),
            clustersecretstores: self
                .cluster
                .resolve_in_group("ClusterSecretStore", "external-secrets.io"),
        }
    }

    /// Open the deterministic "why is this unhealthy?" view for the selection.
    /// Evidence (owned pods, recent events) is gathered off-thread and arrives
    /// as [`Msg::Explain`]; [`crate::explain`] turns it into ranked findings.
    pub(super) fn open_explain(&mut self) {
        if self.kind.is_none() {
            self.flash_warn("select a resource first");
            return;
        }
        // Helm rows are synthetic (backed by storage Secrets) — nothing to
        // diagnose against the Kubernetes health model.
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            self.flash_warn("explain is not available for Helm releases");
            return;
        }
        let Some(obj) = self.selected() else {
            self.flash_warn("no selection to explain");
            return;
        };
        self.set_return_mode();
        self.explain_return = self.return_mode;
        let name = obj.metadata.name.clone().unwrap_or_default();
        self.explain_title = format!("{name} — explain");
        self.explain_items.clear();
        self.explain_pods.clear();
        self.explain_state.select(None);
        self.explain_selection_lost = false;
        self.cancel_gitops_request();
        self.cancel_argocd_request();
        let kinds = self.explain_kinds(&obj);
        self.explain_refresh_source = self.resource_source(
            &obj,
            refresh::RefreshView::Explain {
                kinds: Box::new(kinds),
            },
        );
        self.explain_source = Some(obj);
        self.mode = Mode::Explain;
        self.spawn_explain();
    }

    /// `r` in the explain view — re-gather the evidence for the same object.
    pub(super) fn refresh_explain(&mut self) {
        if self.refresh_task.is_some() {
            self.stop_resource_refresh();
            self.toggle_resource_refresh();
        } else if self.explain_source.is_some() {
            self.spawn_explain();
        }
    }

    /// Gather owned pods and recent events for [`Self::explain_source`], run the
    /// deterministic analysis, and hand the findings back via [`Msg::Explain`].
    fn spawn_explain(&mut self) {
        let Some(source) = self.explain_refresh_source.clone() else {
            return;
        };
        let title = self.explain_title.clone();
        let obj = &source.object;
        let tx = self.tx.clone();
        let epoch = self.context_epoch;
        let genr = self.generation;
        let claim = self.claim_status(format!(
            "explaining {}…",
            obj.metadata.name.clone().unwrap_or_default()
        ));

        if let Some(task) = self.explain_task.take() {
            task.abort();
        }
        self.explain_claim = Some(claim);
        self.explain_request = self.explain_request.wrapping_add(1);
        let request = self.explain_request;
        self.explain_task = Some(tokio::spawn(async move {
            let refresh::RefreshView::Explain { kinds } = &source.view else {
                return;
            };
            let (gathered, pods) = match gather_explain(&source, kinds).await {
                Ok(mut explained) => {
                    prepend_warn_finding(&mut explained.findings, explained.warning);
                    (Ok((explained.source, explained.findings)), explained.pods)
                }
                Err(error) => (Err(error), Vec::new()),
            };
            let (source, findings) = report_result(gathered);
            let _ = tx
                .send(Msg::Explain {
                    epoch,
                    generation: genr,
                    request,
                    claim,
                    title,
                    source,
                    findings,
                    pods,
                })
                .await;
        }));
    }

    pub(super) fn cancel_explain_request(&mut self) {
        if let Some(task) = self.explain_task.take() {
            task.abort();
        }
        self.explain_request = self.explain_request.wrapping_add(1);
        if let Some(claim) = self.explain_claim.take() {
            self.clear_claimed_status(claim);
        }
    }

    pub(super) fn key_explain(&mut self, key: KeyInput) {
        if self.explain_selection_lost
            && self.explain_state.selected().is_none()
            && matches!(
                key.action,
                Some(Action::Accept | Action::Events | Action::Logs)
            )
        {
            self.flash_warn("select a finding before opening its resource, events, or logs");
            return;
        }
        let len = self.explain_items.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => {
                let destination = self.explain_return;
                self.mode = destination;
                self.explain_return = Mode::Table;
                if destination == Mode::Table {
                    self.restore_selection();
                }
            }
            (Some(Action::Down), _) => findings_step(
                &mut self.explain_state,
                &self.explain_items,
                &mut self.findings_scroll,
                true,
            ),
            (Some(Action::Up), _) => findings_step(
                &mut self.explain_state,
                &self.explain_items,
                &mut self.findings_scroll,
                false,
            ),
            (Some(Action::First), _) => {
                if len > 0 {
                    self.explain_state.select(Some(0));
                }
            }
            (Some(Action::Last), _) => {
                if len > 0 {
                    self.explain_state.select(Some(len - 1));
                }
            }
            (Some(Action::Refresh), _) => self.refresh_explain(),
            (Some(Action::AutoRefresh), _) => self.toggle_resource_refresh(),
            (Some(Action::Wrap), _) => self.toggle_findings_wrap(),
            // Direct evidence navigation: jump to the resource behind the
            // selected finding (⏎), or open its events (E) / logs (l). With no
            // target on the current line, E/l fall back to the object being
            // explained — so the whole evidence trail is one keystroke away.
            (Some(Action::Accept), _) => self.explain_goto(),
            (Some(Action::Events), _) => self.explain_events(),
            (Some(Action::Logs), _) => self.explain_logs(),
            _ => {}
        }
        if !matches!(self.mode, Mode::Explain | Mode::Events | Mode::Logs) {
            self.cancel_explain_request();
        }
    }

    /// `w` in a findings view: fold long findings onto more rows, or clip them
    /// at the right edge for a denser overview.
    pub(super) fn toggle_findings_wrap(&mut self) {
        self.findings_wrap = !self.findings_wrap;
        self.flash = format!("wrap: {}", if self.findings_wrap { "on" } else { "off" });
        self.flash_err = false;
    }

    /// The navigation target of the highlighted finding, if any.
    fn selected_target(&self) -> Option<crate::explain::Target> {
        self.explain_state
            .selected()
            .and_then(|i| self.explain_items.get(i))
            .and_then(|f| f.target.clone())
    }

    /// ⏎ — land on the resource behind the selected finding (a blocking pod,
    /// Service, Secret, Gateway, workload, Issuer, SecretStore, etc.), as a
    /// name-filtered table view.
    fn explain_goto(&mut self) {
        let Some(t) = self.selected_target() else {
            self.flash_warn("no resource to jump to on this line");
            return;
        };
        if self.cluster.resolve(&t.plural).is_none() {
            self.flash_warn(&format!("{} kind unavailable", t.plural));
            return;
        }
        let short = t.plural.split('.').next().unwrap_or(&t.plural);
        self.drill_to(
            &t.plural,
            t.namespace.unwrap_or_default(),
            None,
            Some(format!("metadata.name={}", t.name)),
            format!("{}/{}", trim_s(short), t.name),
        );
        self.mode = Mode::Table;
    }

    /// `E` — open the event stream for the selected finding's target, or (no
    /// target) the object being explained.
    fn explain_events(&mut self) {
        match self.selected_target() {
            Some(t) => self.open_events_for(t.name, t.namespace.unwrap_or_default(), None),
            None => self.open_events(),
        }
    }

    /// `l` — stream logs for the selected finding's target pod, or (no target)
    /// the object being explained.
    fn explain_logs(&mut self) {
        match self.selected_target() {
            Some(t) if t.plural == "pods" => {
                let ns = t.namespace.unwrap_or_default();
                let pod = self.explain_pods.iter().find(|p| {
                    p.metadata.name.as_deref() == Some(t.name.as_str())
                        && p.metadata.namespace.as_deref().unwrap_or_default() == ns
                });
                let (source, title) = match pod {
                    Some(pod) => logs::pod_log_source(pod),
                    None => (
                        LogSource::Pod {
                            ns,
                            name: t.name.clone(),
                            uid: None,
                            containers: vec![],
                            default: None,
                            all_containers: false,
                        },
                        format!("{} — logs", t.name),
                    ),
                };
                self.launch_logs(source, title);
            }
            _ => self.open_logs(),
        }
    }
}

fn compact_api_err(err: &kube::Error) -> String {
    match err {
        kube::Error::Api(status) if !status.reason.is_empty() => {
            format!("{} ({})", status.reason, status.code)
        }
        kube::Error::Api(status) => format!("HTTP {}", status.code),
        other => crate::text::one_line(&other.to_string()),
    }
}

fn qualified_plural(kind: &Kind) -> String {
    let plural = kind.ar.plural.to_lowercase();
    if kind.ar.group.is_empty() {
        plural
    } else {
        format!("{plural}.{}", kind.ar.group.to_lowercase())
    }
}

async fn list_with(
    client: &Client,
    ar: &ApiResource,
    namespaced: bool,
    ns: &str,
    params: &ListParams,
) -> Result<Vec<DynamicObject>, String> {
    let api = crate::k8s::dynamic_api(client.clone(), ar, namespaced, ns);
    api.list(params)
        .await
        .map(|l| l.items)
        .map_err(|e| format!("listing {}: {e}", ar.plural))
}

async fn get_lookup(
    client: &Client,
    ar: &ApiResource,
    namespaced: bool,
    ns: &str,
    name: &str,
) -> Lookup<DynamicObject> {
    let api = crate::k8s::dynamic_api(client.clone(), ar, namespaced, ns);
    match api.get(name).await {
        Ok(obj) => Lookup::Found(obj),
        Err(kube::Error::Api(status)) if status.code == 404 => Lookup::NotFound,
        Err(kube::Error::Api(status)) if status.code == 403 => {
            Lookup::Unknown("forbidden (RBAC)".into())
        }
        Err(e) => Lookup::Unknown(compact_api_err(&e)),
    }
}

async fn list_lookup(
    client: &Client,
    ar: &ApiResource,
    namespaced: bool,
    ns: &str,
    params: &ListParams,
) -> Listed {
    let api = crate::k8s::dynamic_api(client.clone(), ar, namespaced, ns);
    match api.list(params).await {
        Ok(list) => Listed::Items(list.items),
        Err(kube::Error::Api(status)) if status.code == 403 => {
            Listed::Unavailable("forbidden (RBAC)".into())
        }
        Err(e) => Listed::Unavailable(compact_api_err(&e)),
    }
}

fn endpointslices_ar(kinds: &ExplainKinds) -> ApiResource {
    kinds.endpointslices.as_ref().map_or_else(
        || ApiResource::erase::<k8s_openapi::api::discovery::v1::EndpointSlice>(&()),
        |k| k.ar.clone(),
    )
}

fn endpoints_ar(kinds: &ExplainKinds) -> ApiResource {
    kinds.endpoints.as_ref().map_or_else(
        || ApiResource::erase::<k8s_openapi::api::core::v1::Endpoints>(&()),
        |k| k.ar.clone(),
    )
}

fn services_ar(kinds: &ExplainKinds) -> ApiResource {
    kinds.services.as_ref().map_or_else(
        || ApiResource::erase::<k8s_openapi::api::core::v1::Service>(&()),
        |k| k.ar.clone(),
    )
}

fn secrets_ar(kinds: &ExplainKinds) -> ApiResource {
    kinds.secrets.as_ref().map_or_else(
        || ApiResource::erase::<k8s_openapi::api::core::v1::Secret>(&()),
        |k| k.ar.clone(),
    )
}

fn ingressclasses_ar(kinds: &ExplainKinds) -> ApiResource {
    kinds.ingressclasses.as_ref().map_or_else(
        || ApiResource::erase::<k8s_openapi::api::networking::v1::IngressClass>(&()),
        |k| k.ar.clone(),
    )
}

async fn fetch_service_endpoints(
    client: &Client,
    slices_ar: &ApiResource,
    ep_ar: &ApiResource,
    ns: &str,
    svc_name: &str,
) -> (Listed, Option<Lookup<DynamicObject>>) {
    let params = ListParams::default().labels(&format!("kubernetes.io/service-name={svc_name}"));
    let slices = list_lookup(client, slices_ar, true, ns, &params).await;
    let need_fallback = match &slices {
        Listed::Items(items) => items.is_empty(),
        Listed::Unavailable(_) => true,
    };
    let endpoints = if need_fallback {
        Some(get_lookup(client, ep_ar, true, ns, svc_name).await)
    } else {
        None
    };
    (slices, endpoints)
}

async fn fetch_services_and_endpoints(
    client: &Client,
    kinds: &ExplainKinds,
    refs: Vec<(String, String)>,
    extra: &mut ExtraEvidence,
) {
    let svc_ar = services_ar(kinds);
    let slices_ar = endpointslices_ar(kinds);
    let ep_ar = endpoints_ar(kinds);

    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for key in refs {
        if seen.insert(key.clone()) {
            unique.push(key);
        }
    }

    let capped: Vec<(String, String)> = unique.iter().take(MAX_EXPLAIN_REFS).cloned().collect();
    for skipped in unique.into_iter().skip(MAX_EXPLAIN_REFS) {
        extra.services.insert(
            skipped,
            Lookup::Unknown("omitted (lookup limit reached)".into()),
        );
    }

    let fetched: Vec<((String, String), Lookup<DynamicObject>)> = stream::iter(capped)
        .map(|(ns, name)| {
            let client = client.clone();
            let ar = svc_ar.clone();
            async move {
                let res = get_lookup(&client, &ar, true, &ns, &name).await;
                ((ns, name), res)
            }
        })
        .buffer_unordered(MAX_EXPLAIN_CONCURRENCY)
        .collect()
        .await;

    let mut need_eps = Vec::new();
    for (key, res) in fetched {
        if let Lookup::Found(ref svc) = res
            && svc.data.pointer("/spec/type").and_then(Value::as_str) != Some("ExternalName")
        {
            need_eps.push(key.clone());
        }
        extra.services.insert(key, res);
    }

    let ep_results: Vec<((String, String), EndpointSummary)> = stream::iter(need_eps)
        .map(|(ns, name)| {
            let client = client.clone();
            let slices_ar = slices_ar.clone();
            let ep_ar = ep_ar.clone();
            async move {
                let (slices, ep) =
                    fetch_service_endpoints(&client, &slices_ar, &ep_ar, &ns, &name).await;
                let summary = crate::explain::summarize_endpoints(Some(&slices), ep.as_ref());
                ((ns, name), summary)
            }
        })
        .buffer_unordered(MAX_EXPLAIN_CONCURRENCY)
        .collect()
        .await;

    for (key, summary) in ep_results {
        extra.service_endpoints.insert(key, summary);
    }
}

async fn fetch_secrets(
    client: &Client,
    kinds: &ExplainKinds,
    refs: Vec<(String, String)>,
    extra: &mut ExtraEvidence,
) {
    let ar = secrets_ar(kinds);
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for key in refs {
        if seen.insert(key.clone()) {
            unique.push(key);
        }
    }
    let capped: Vec<(String, String)> = unique.iter().take(MAX_EXPLAIN_REFS).cloned().collect();
    for skipped in unique.into_iter().skip(MAX_EXPLAIN_REFS) {
        extra.secrets.insert(
            skipped,
            Lookup::Unknown("omitted (lookup limit reached)".into()),
        );
    }
    let fetched: Vec<((String, String), Lookup<DynamicObject>)> = stream::iter(capped)
        .map(|(ns, name)| {
            let client = client.clone();
            let ar = ar.clone();
            async move {
                let res = get_lookup(&client, &ar, true, &ns, &name).await;
                ((ns, name), res)
            }
        })
        .buffer_unordered(MAX_EXPLAIN_CONCURRENCY)
        .collect()
        .await;
    for (key, res) in fetched {
        extra.secrets.insert(key, res);
    }
}

/// What [`crate::explain`] reads besides the object itself.
pub(super) struct Gathered {
    pub(super) pods: Vec<DynamicObject>,
    pub(super) pods_listed: bool,
    pub(super) related: Vec<DynamicObject>,
    pub(super) related_listed: bool,
    pub(super) storage_classes: Option<Vec<DynamicObject>>,
    pub(super) events: Vec<DynamicObject>,
    pub(super) events_v1: bool,
    pub(super) extra: ExtraEvidence,
}

impl Gathered {
    pub(super) fn evidence<'a>(
        &'a self,
        kind: &'a str,
        plural: &'a str,
        obj: &'a DynamicObject,
    ) -> crate::explain::Evidence<'a> {
        crate::explain::Evidence {
            kind,
            plural,
            obj,
            pods: &self.pods,
            pods_listed: self.pods_listed,
            related: &self.related,
            related_listed: self.related_listed,
            storage_classes: self.storage_classes.as_deref(),
            events: &self.events,
            events_v1: self.events_v1,
            extra: &self.extra,
        }
    }
}

/// Collect the evidence for one object: the pods it owns, runs, or serves,
/// related objects (Jobs, EndpointSlices/Endpoints, IngressClasses, backend
/// Services, TLS/target Secrets, Gateways, HPA targets, cert-manager issuance
/// chains, External Secrets stores), and recent events regarding all of them.
/// Failures degrade honestly and are never mistaken for missing objects.
pub(super) async fn gather_evidence(
    client: &Client,
    plural: &str,
    obj: &DynamicObject,
    kinds: &ExplainKinds,
    warn: &mut Option<String>,
) -> Gathered {
    let ns = obj.metadata.namespace.as_deref().unwrap_or_default();
    let name = obj.metadata.name.as_deref().unwrap_or_default();
    let pods_kind = kinds.pods.as_ref().map(|k| (&k.ar, k.namespaced));
    let events_kind = kinds.events.as_ref().map(|k| (&k.ar, k.namespaced));

    let mut related = Ok(Vec::new());
    let mut extra = ExtraEvidence::default();
    let mut extra_event_objs: Vec<DynamicObject> = Vec::new();

    // Many users may not list cluster-scoped StorageClasses. The analysis
    // then says the class is unknown rather than missing.
    let storage_classes = if plural == "persistentvolumeclaims" {
        let classes = ApiResource::erase::<k8s_openapi::api::storage::v1::StorageClass>(&());
        list_with(client, &classes, false, "", &ListParams::default())
            .await
            .ok()
    } else {
        None
    };

    let labels = |selector: &str| ListParams::default().labels(selector);
    let pods: Result<Vec<DynamicObject>, String> = match (plural, pods_kind) {
        ("pods", _) => Ok(vec![obj.clone()]),
        (
            "deployments" | "statefulsets" | "daemonsets" | "replicasets" | "poddisruptionbudgets",
            Some((ar, nsd)),
        ) => match label_selector(obj, "matchLabels") {
            Some(selector) => list_with(client, ar, nsd, ns, &labels(&selector)).await,
            None => Ok(Vec::new()),
        },
        ("services", Some((ar, nsd))) => {
            if obj.data.pointer("/spec/type").and_then(Value::as_str) == Some("ExternalName") {
                Ok(Vec::new())
            } else {
                match label_selector(obj, "selector") {
                    Some(selector) => list_with(client, ar, nsd, ns, &labels(&selector)).await,
                    None => Ok(Vec::new()),
                }
            }
        }
        // A Job's selector can be set by hand and match other pods, so keep
        // only the pods the Job created.
        ("jobs", Some((ar, nsd))) => match label_selector(obj, "matchLabels") {
            Some(selector) => list_with(client, ar, nsd, ns, &labels(&selector))
                .await
                .map(|pods| owned_by(pods, obj)),
            None => Ok(Vec::new()),
        },
        ("nodes", Some((ar, nsd))) => {
            let params = ListParams::default().fields(&format!("spec.nodeName={name}"));
            list_with(client, ar, nsd, "", &params).await
        }
        ("persistentvolumeclaims", Some((ar, nsd))) => {
            list_with(client, ar, nsd, ns, &ListParams::default())
                .await
                .map(|pods| pods.into_iter().filter(|p| mounts_claim(p, name)).collect())
        }
        ("cronjobs", pods_kind) => {
            let jobs = ApiResource::erase::<k8s_openapi::api::batch::v1::Job>(&());
            related = list_with(client, &jobs, true, ns, &ListParams::default())
                .await
                .map(|jobs| owned_by(jobs, obj));
            let latest = related.as_ref().ok().and_then(|jobs| {
                jobs.iter()
                    .max_by_key(|j| j.metadata.creation_timestamp.as_ref().map(|t| t.0))
            });
            match (pods_kind, latest) {
                (Some((ar, nsd)), Some(job)) => match label_selector(job, "matchLabels") {
                    Some(selector) => list_with(client, ar, nsd, ns, &labels(&selector))
                        .await
                        .map(|pods| owned_by(pods, job)),
                    None => Ok(Vec::new()),
                },
                _ => Ok(Vec::new()),
            }
        }
        _ => Ok(Vec::new()),
    };

    // Kind-specific networking, scaling, and CRD evidence.
    match plural {
        "services" => {
            if obj.data.pointer("/spec/type").and_then(Value::as_str) != Some("ExternalName") {
                let slices_ar = endpointslices_ar(kinds);
                let ep_ar = endpoints_ar(kinds);
                let (slices, ep) =
                    fetch_service_endpoints(client, &slices_ar, &ep_ar, ns, name).await;
                extra.endpoint_slices = Some(slices);
                extra.endpoints = ep;
            }
        }
        "ingresses" => {
            let ic_ar = ingressclasses_ar(kinds);
            extra.ingress_classes = list_with(client, &ic_ar, false, "", &ListParams::default())
                .await
                .ok();
            let svc_refs: Vec<(String, String)> = crate::explain::ingress_backend_refs(obj)
                .into_iter()
                .map(|b| (ns.to_string(), b.service_name))
                .collect();
            let sec_refs: Vec<(String, String)> = crate::explain::ingress_tls_secrets(obj)
                .into_iter()
                .map(|s| (ns.to_string(), s))
                .collect();
            fetch_services_and_endpoints(client, kinds, svc_refs, &mut extra).await;
            fetch_secrets(client, kinds, sec_refs, &mut extra).await;
        }
        "httproutes" => {
            let parent_refs = crate::explain::httproute_parent_refs(obj);
            let mut gw_keys = Vec::new();
            let mut seen_gws = HashSet::new();
            for p in parent_refs {
                if p.kind.eq_ignore_ascii_case("Gateway")
                    && p.group.eq_ignore_ascii_case("gateway.networking.k8s.io")
                {
                    let key = (p.namespace, p.name);
                    if seen_gws.insert(key.clone()) {
                        gw_keys.push(key);
                    }
                }
            }
            if let Some(gw_kind) = kinds.gateways.as_ref() {
                let capped: Vec<(String, String)> =
                    gw_keys.iter().take(MAX_EXPLAIN_REFS).cloned().collect();
                for skipped in gw_keys.into_iter().skip(MAX_EXPLAIN_REFS) {
                    extra.gateways.insert(
                        skipped,
                        Lookup::Unknown("omitted (lookup limit reached)".into()),
                    );
                }
                let fetched: Vec<((String, String), Lookup<DynamicObject>)> = stream::iter(capped)
                    .map(|(gns, gname)| {
                        let client = client.clone();
                        let ar = gw_kind.ar.clone();
                        let nsd = gw_kind.namespaced;
                        async move {
                            let res = get_lookup(&client, &ar, nsd, &gns, &gname).await;
                            ((gns, gname), res)
                        }
                    })
                    .buffer_unordered(MAX_EXPLAIN_CONCURRENCY)
                    .collect()
                    .await;
                for (key, res) in fetched {
                    extra.gateways.insert(key, res);
                }
            } else {
                for key in gw_keys.into_iter().take(MAX_EXPLAIN_REFS) {
                    extra.gateways.insert(
                        key,
                        Lookup::Unknown("Gateway kind not in API discovery".into()),
                    );
                }
            }
            let svc_refs: Vec<(String, String)> = crate::explain::httproute_backend_refs(obj)
                .into_iter()
                .filter(|b| b.kind.eq_ignore_ascii_case("Service") && b.group.is_empty())
                .map(|b| (b.namespace, b.name))
                .collect();
            fetch_services_and_endpoints(client, kinds, svc_refs, &mut extra).await;
        }
        "horizontalpodautoscalers" => {
            if let Some(tref) = crate::explain::hpa_scale_target_ref(obj) {
                let key = (tref.group.to_lowercase(), tref.kind.to_lowercase());
                let resolved = kinds.scale_targets.get(&key);
                match resolved {
                    Some(k) => {
                        let lookup = get_lookup(client, &k.ar, k.namespaced, ns, &tref.name).await;
                        extra.scale_target = Some((Some(qualified_plural(k)), lookup));
                    }
                    None => {
                        extra.scale_target = Some((
                            None,
                            Lookup::Unknown(format!("{} kind not in API discovery", tref.kind)),
                        ));
                    }
                }
            }
        }
        "certificates" => {
            // Target Secret.
            if let Some(sec_name) = obj
                .data
                .pointer("/spec/secretName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                fetch_secrets(
                    client,
                    kinds,
                    vec![(ns.to_string(), sec_name.to_string())],
                    &mut extra,
                )
                .await;
            }
            // Referenced Issuer / ClusterIssuer.
            if let Some(iref) = crate::explain::cert_issuer_ref(obj) {
                let key = (iref.group.to_lowercase(), iref.kind.to_lowercase());
                match kinds.issuers.get(&key) {
                    Some(k) => {
                        let scope_ns = if k.namespaced { ns } else { "" };
                        let lookup =
                            get_lookup(client, &k.ar, k.namespaced, scope_ns, &iref.name).await;
                        extra.issuer = Some((Some(qualified_plural(k)), lookup));
                    }
                    None => {
                        extra.issuer = Some((
                            None,
                            Lookup::Unknown(format!("{} kind not in API discovery", iref.kind)),
                        ));
                    }
                }
            }
            // CertificateRequests -> Orders -> Challenges chain.
            if let Some(cr_kind) = kinds.certificaterequests.as_ref() {
                let listed = list_lookup(
                    client,
                    &cr_kind.ar,
                    cr_kind.namespaced,
                    ns,
                    &ListParams::default(),
                )
                .await;
                let has_matched_crs = match &listed {
                    Listed::Items(items) => {
                        let cert_uid = obj.metadata.uid.as_deref();
                        let matched: Vec<DynamicObject> = items
                            .iter()
                            .filter(|cr| {
                                cert_uid.is_some_and(|u| {
                                    cr.metadata
                                        .owner_references
                                        .iter()
                                        .flatten()
                                        .any(|r| r.uid == u)
                                }) || cr
                                    .metadata
                                    .annotations
                                    .as_ref()
                                    .and_then(|a| a.get("cert-manager.io/certificate-name"))
                                    .is_some_and(|n| n == name)
                            })
                            .cloned()
                            .collect();
                        let any = !matched.is_empty();
                        extra_event_objs.extend(matched);
                        any
                    }
                    Listed::Unavailable(_) => false,
                };
                extra.certificate_requests = Some(listed);

                if has_matched_crs && let Some(order_kind) = kinds.orders.as_ref() {
                    let orders = list_lookup(
                        client,
                        &order_kind.ar,
                        order_kind.namespaced,
                        ns,
                        &ListParams::default(),
                    )
                    .await;
                    let cr_uids: HashSet<String> = extra_event_objs
                        .iter()
                        .filter_map(|o| o.metadata.uid.clone())
                        .collect();
                    let matched_orders: Vec<DynamicObject> = match &orders {
                        Listed::Items(items) => items
                            .iter()
                            .filter(|o| {
                                o.metadata
                                    .owner_references
                                    .iter()
                                    .flatten()
                                    .any(|r| cr_uids.contains(&r.uid))
                            })
                            .cloned()
                            .collect(),
                        Listed::Unavailable(_) => Vec::new(),
                    };
                    let order_uids: HashSet<String> = matched_orders
                        .iter()
                        .filter_map(|o| o.metadata.uid.clone())
                        .collect();
                    extra_event_objs.extend(matched_orders);
                    extra.orders = Some(orders);

                    if !order_uids.is_empty()
                        && let Some(ch_kind) = kinds.challenges.as_ref()
                    {
                        let challenges = list_lookup(
                            client,
                            &ch_kind.ar,
                            ch_kind.namespaced,
                            ns,
                            &ListParams::default(),
                        )
                        .await;
                        if let Listed::Items(items) = &challenges {
                            for ch in items {
                                if ch
                                    .metadata
                                    .owner_references
                                    .iter()
                                    .flatten()
                                    .any(|r| order_uids.contains(&r.uid))
                                {
                                    extra_event_objs.push(ch.clone());
                                }
                            }
                        }
                        extra.challenges = Some(challenges);
                    }
                }
            }
        }
        "externalsecrets" => {
            if let Some(target_name) = crate::explain::external_secret_target_name(obj) {
                fetch_secrets(
                    client,
                    kinds,
                    vec![(ns.to_string(), target_name)],
                    &mut extra,
                )
                .await;
            }
            let store_refs = crate::explain::external_secret_store_refs(obj);
            for sref in store_refs.into_iter().take(MAX_EXPLAIN_REFS) {
                let is_cluster = sref.kind.eq_ignore_ascii_case("ClusterSecretStore");
                let store_ns = if is_cluster { "" } else { ns };
                let key = (sref.kind.clone(), store_ns.to_string(), sref.name.clone());
                let kind_opt = if is_cluster {
                    kinds.clustersecretstores.as_ref()
                } else {
                    kinds.secretstores.as_ref()
                };
                match kind_opt {
                    Some(k) => {
                        let lookup =
                            get_lookup(client, &k.ar, k.namespaced, store_ns, &sref.name).await;
                        extra
                            .secret_stores
                            .insert(key, (Some(qualified_plural(k)), lookup));
                    }
                    None => {
                        extra.secret_stores.insert(
                            key,
                            (
                                None,
                                Lookup::Unknown(format!("{} kind not in API discovery", sref.kind)),
                            ),
                        );
                    }
                }
            }
        }
        _ => {}
    }

    let mut unwrap = |listed: Result<Vec<DynamicObject>, String>| match listed {
        Ok(items) => (items, true),
        Err(e) => {
            warn.get_or_insert(e);
            (Vec::new(), false)
        }
    };
    let (pods, mut pods_listed) = unwrap(pods);
    // Without a pods kind in discovery nothing was listed, so the empty set
    // says nothing about which pods exist.
    if pods_kind.is_none() && plural != "pods" {
        pods_listed = false;
    }
    let (related, related_listed) = unwrap(related);
    let (events, events_v1) = match events_kind {
        Some((ar, nsd)) => {
            let v1 = ar.group == "events.k8s.io";
            let all = list_or_warn(client, ar, nsd, ns, warn).await;
            let regarding: Vec<DynamicObject> = pods
                .iter()
                .chain(&related)
                .chain(&extra_event_objs)
                .cloned()
                .collect();
            (filter_events(&all, obj, &regarding, v1), v1)
        }
        None => (Vec::new(), false),
    };
    Gathered {
        pods,
        pods_listed,
        related,
        related_listed,
        storage_classes,
        events,
        events_v1,
        extra,
    }
}

/// The objects `owner` owns.
fn owned_by(objects: Vec<DynamicObject>, owner: &DynamicObject) -> Vec<DynamicObject> {
    let Some(uid) = owner.metadata.uid.as_deref() else {
        return objects;
    };
    objects
        .into_iter()
        .filter(|o| {
            o.metadata
                .owner_references
                .iter()
                .flatten()
                .any(|r| r.uid == uid)
        })
        .collect()
}

/// Whether `pod` mounts the PersistentVolumeClaim `claim`.
fn mounts_claim(pod: &DynamicObject, claim: &str) -> bool {
    pod.data
        .pointer("/spec/volumes")
        .and_then(Value::as_array)
        .is_some_and(|volumes| {
            volumes.iter().any(|v| {
                v.pointer("/persistentVolumeClaim/claimName")
                    .and_then(Value::as_str)
                    == Some(claim)
            })
        })
}

/// Keep only events that regard the object or one of its pods, matching by UID
/// (falling back to name when an event carries no UID).
pub(super) fn filter_events(
    all: &[DynamicObject],
    obj: &DynamicObject,
    pods: &[DynamicObject],
    events_v1: bool,
) -> Vec<DynamicObject> {
    let field = if events_v1 {
        "regarding"
    } else {
        "involvedObject"
    };
    let mut uids: HashSet<&str> = HashSet::new();
    // Without a UID an event is matched by namespace and name, so a pod of the
    // same name in another namespace does not count.
    let mut names: HashSet<(&str, &str)> = HashSet::new();
    for o in std::iter::once(obj).chain(pods.iter()) {
        if let Some(u) = o.metadata.uid.as_deref() {
            uids.insert(u);
        }
        if let Some(n) = o.metadata.name.as_deref() {
            names.insert((o.metadata.namespace.as_deref().unwrap_or_default(), n));
        }
    }
    all.iter()
        .filter(|e| {
            let inv = e.data.get(field);
            let uid = inv.and_then(|o| o.get("uid")).and_then(|v| v.as_str());
            let name = inv.and_then(|o| o.get("name")).and_then(|v| v.as_str());
            let namespace = inv
                .and_then(|o| o.get("namespace"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            match uid {
                Some(u) => uids.contains(u),
                None => name.is_some_and(|n| names.contains(&(namespace, n))),
            }
        })
        .cloned()
        .collect()
}

/// The result of one explain gather: the re-read object, its findings, the
/// pods the findings can point at, and a warning when evidence is partial.
pub(super) struct Explained {
    pub(super) source: DynamicObject,
    pub(super) findings: Vec<crate::explain::Finding>,
    pub(super) pods: Vec<DynamicObject>,
    pub(super) warning: Option<String>,
}

pub(super) async fn gather_explain(
    source: &refresh::RefreshSource,
    kinds: &ExplainKinds,
) -> Result<Explained, String> {
    let obj = source.read().await?;
    let plural = source.kind.ar.plural.as_str();
    let mut warning = None;
    let gathered = gather_evidence(&source.client, plural, &obj, kinds, &mut warning).await;
    let findings = crate::explain::explain(&gathered.evidence(&source.kind.ar.kind, plural, &obj));
    Ok(Explained {
        source: obj,
        findings,
        pods: gathered.pods,
        warning,
    })
}
