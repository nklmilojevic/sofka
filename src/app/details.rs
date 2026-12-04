use super::*;
use crate::store::CrossDiffOutcome;

/// Maximum wall-clock budget for a cross-context `:diff` fetch (connect +
/// discovery + GET), so an unreachable cluster fails cleanly instead of
/// hanging the loading view forever.
const CROSS_DIFF_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CrossDiffTarget {
    pub context: String,
    pub namespace: Option<String>,
}

impl App {
    // ----- detail / describe --------------------------------------------

    /// Remember which view a transient sub-view (logs/detail/diff) was opened
    /// from, so `esc` returns there (e.g. back to the xray tree, not the table).
    pub(super) fn set_return_mode(&mut self) {
        self.stop_resource_refresh();
        self.clear_document_source();
        self.stop_plugins();
        // A transient sub-view (logs/detail/events) opened from a list-style
        // view returns to that view, not the table underneath it.
        self.return_mode = match self.mode {
            Mode::Xray => Mode::Xray,
            Mode::Explain => Mode::Explain,
            Mode::Adjacent => Mode::Adjacent,
            _ => Mode::Table,
        };
        // Remember the selected row so we can land back on it.
        self.return_selection = self.selected_ref().map(|o| self.key_of(o));
    }

    /// Re-select the row remembered by [`set_return_mode`], by identity, so the
    /// cursor returns to the same object even if the list shifted meanwhile.
    pub(super) fn restore_selection(&mut self) {
        let Some(key) = self.return_selection.take() else {
            return;
        };
        if let Some(i) = self.row_index(&key) {
            self.table_state.select(Some(i));
        }
    }

    pub(super) fn open_detail(&mut self) {
        self.set_return_mode();
        let Some(obj) = self.selected_ref() else {
            return;
        };
        // Helm rows are backed by the raw storage Secret — `y` should show
        // the rendered chart manifest, not that Secret's own YAML.
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            match crate::helm::decode(obj) {
                Some(rel) => {
                    self.detail = Scrollable {
                        wrap: self.detail.wrap,
                        title: format!("{} v{} — manifest", rel.name, rel.revision),
                        yaml: true,
                        lines: rel.manifest.lines().map(String::from).collect(),
                        ..Default::default()
                    };
                    self.mode = Mode::Detail;
                }
                None => self.flash_warn("could not decode this Helm release revision"),
            }
            return;
        }
        let obj = obj.clone();
        self.show_yaml(&obj);
    }

    /// The YAML view of one object — the selected row, or a row of a list
    /// view that already holds the object.
    pub(super) fn show_yaml(&mut self, obj: &DynamicObject) {
        self.stop_resource_refresh();
        self.clear_document_source();
        self.document_source = self.resource_source(
            obj,
            refresh::RefreshView::Yaml {
                managed_fields: false,
            },
        );
        let title = obj.metadata.name.clone().unwrap_or_else(|| "object".into());
        let mut object = obj.clone();
        object.metadata.managed_fields = None;
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            title: format!("{title} — YAML"),
            yaml: true,
            lines: self.object_yaml(&object).into(),
            ..Default::default()
        };
        self.mode = Mode::Detail;
    }

    /// Show the selected Secret with its `data` base64-decoded (k9s `x`), as
    /// it would appear in `stringData`. A plain [`Mode::Detail`] view, so `/`
    /// search and `c` copy work like every other single-document view.
    pub(super) fn open_decoded_secret(&mut self) {
        self.set_return_mode();
        self.show_decoded_secret();
    }

    /// The decoded-secret view itself, without touching the return mode — the
    /// in-document `x` binding lands here, so esc still returns to wherever
    /// the describe/YAML view was opened from.
    pub(super) fn show_decoded_secret(&mut self) {
        let obj = self
            .document_source
            .as_ref()
            .map(|source| source.object.clone())
            .or_else(|| self.selected());
        let Some(obj) = obj else { return };
        if obj
            .data
            .get("data")
            .and_then(Value::as_object)
            .is_none_or(|data| data.is_empty())
        {
            self.flash_warn("secret has no data");
            return;
        }
        self.stop_resource_refresh();
        self.clear_document_source();
        self.document_source = self.resource_source(&obj, refresh::RefreshView::DecodedSecret);
        let title = obj.metadata.name.as_deref().unwrap_or("secret");
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            title: format!("{title} - decoded"),
            lines: decoded_secret_lines(&obj).into(),
            ..Default::default()
        };
        self.mode = Mode::Detail;
    }

    /// Describe off-thread using native specialized or generic renderers.
    /// Only the compatibility kubectl path falls back to cached YAML.
    pub(super) fn describe(&mut self) {
        self.set_return_mode();
        let Some(obj) = self.selected_ref() else {
            return;
        };
        // No `kubectl describe` for a Helm release's storage Secret — show
        // the rendered NOTES.txt instead, decoded synchronously (cheap, no
        // subprocess needed).
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            match crate::helm::decode(obj) {
                Some(rel) => {
                    let lines = if rel.notes.is_empty() {
                        vec!["<no notes>".to_string()]
                    } else {
                        rel.notes.lines().map(String::from).collect()
                    };
                    self.detail = Scrollable {
                        wrap: self.detail.wrap,
                        title: format!("{} v{} — notes", rel.name, rel.revision),
                        lines: lines.into(),
                        ..Default::default()
                    };
                    self.mode = Mode::Detail;
                }
                None => self.flash_warn("could not decode this Helm release revision"),
            }
            return;
        }
        let resource = self.kubectl_resource();
        let obj = obj.clone();
        self.describe_object(resource, &obj);
    }

    /// Describe one object, retaining the backend and identity for refresh.
    pub(super) fn describe_object(&mut self, resource: String, obj: &DynamicObject) {
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone();

        // Cached YAML remains a compatibility fallback only in kubectl-default mode.
        let yaml = (!self.native_describe).then(|| self.object_yaml(obj));

        let tx = self.tx.clone();
        let genr = self.generation;
        let mut argv = self.kubectl_base();
        argv.push("describe".into());
        if let Some(ns) = &ns {
            argv.push("-n".into());
            argv.push(ns.clone());
        }
        argv.extend(["--".into(), resource, name.clone()]);
        let claim = self.claim_status(format!("describing {name}…"));
        self.stop_resource_refresh();
        self.clear_document_source();
        self.document_source =
            self.resource_source(obj, refresh::RefreshView::Describe(argv.clone()));
        self.describe_source = Some((claim, argv.clone()));
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            title: format!("{name} - describe"),
            lines: vec!["loading describe...".into()].into(),
            ..Default::default()
        };
        self.mode = Mode::Detail;
        if self.native_describe
            && let Some(source) = self.document_source.as_mut()
            && deskribe::supports(&source.kind.ar)
        {
            source.view = refresh::RefreshView::NativeDescribe;
            let source = source.clone();
            self.describe_task = Some(tokio::spawn(async move {
                let result = deskribe::fetch(source.client, &source.kind.ar, &source.object)
                    .await
                    .map(|(object, output)| (Box::new(object), output));
                let _ = tx
                    .send(Msg::NativeDescribeReady {
                        generation: genr,
                        claim,
                        result,
                    })
                    .await;
            }));
            return;
        }
        if self.native_describe {
            self.detail.title = format!("{name} — describe (kubectl fallback)");
            self.detail.replace_lines(
                vec!["native description unavailable; loading kubectl fallback...".into()].into(),
            );
        }
        self.describe_task = Some(tokio::spawn(async move {
            let output = tokio::process::Command::new(&argv[0])
                .args(&argv[1..])
                .kill_on_drop(true)
                .output()
                .await;
            let msg = kubectl_describe_message(genr, claim, &name, yaml, output);
            let _ = tx.send(msg).await;
        }));
    }

    /// Render an object as YAML lines, stamping its type if missing.
    pub(super) fn object_yaml(&self, obj: &DynamicObject) -> Vec<String> {
        let mut obj = obj.clone();
        if let Some(kind) = &self.kind
            && obj.types.is_none()
        {
            obj.types = Some(TypeMeta {
                api_version: kind.ar.api_version.clone(),
                kind: kind.ar.kind.clone(),
            });
        }
        serde_yaml::to_string(&obj)
            .unwrap_or_else(|e| format!("# error: {e}"))
            .lines()
            .map(String::from)
            .collect()
    }

    /// Diff the live object against its `last-applied-configuration`
    /// (k9s-style), or — when that annotation is absent, as it is for every
    /// Flux/Helm-managed object — against the previous revision this session's
    /// watch saw, so "what just changed?" has an answer on GitOps clusters.
    ///
    /// When two visible rows are marked with `space`, compares those two rows
    /// directly instead (including decoded Helm revisions in `helmhistory`).
    pub fn open_diff(&mut self) {
        if !self.marked.is_empty() {
            let marked: Vec<DynamicObject> = self
                .rows()
                .into_iter()
                .filter(|o| self.marked.contains(&self.key_of(o)))
                .cloned()
                .collect();
            if marked.len() > 2 {
                self.flash_warn("mark exactly two rows to compare with :diff");
                return;
            }
            if marked.len() == 2 {
                self.open_two_object_diff(marked[0].clone(), marked[1].clone());
                return;
            }
        }
        self.set_return_mode();
        let Some(obj) = self.selected() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();

        let last = obj
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get("kubectl.kubernetes.io/last-applied-configuration"))
            .cloned();

        let (baseline_yaml, baseline_label) = match last {
            Some(last_json) => {
                let yaml = serde_json::from_str::<Value>(&last_json)
                    .ok()
                    .and_then(|v| serde_yaml::to_string(&v).ok())
                    .unwrap_or(last_json);
                (yaml, "last-applied")
            }
            None => {
                let key = self.key_of(&obj);
                let Some(prev) = self.prev_revisions.get(self.view_plural(), &key) else {
                    self.flash_warn(
                        "nothing to diff: no last-applied annotation, \
                         and no change seen this session",
                    );
                    return;
                };
                (diffable_yaml(prev.clone()), "session: previous")
            }
        };

        let source = self.resource_source(
            &obj,
            refresh::RefreshView::Diff {
                baseline: baseline_yaml.clone(),
            },
        );
        let live_yaml = diffable_yaml(obj);
        let lines = diff_lines(&baseline_yaml, &live_yaml);
        if lines.iter().all(|l| l.starts_with(' ')) {
            self.flash = format!("no diff: live matches {baseline_label}");
            self.flash_err = false;
        }
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            title: format!("{name} — diff ({baseline_label} → live)"),
            lines: lines.into(),
            ..Default::default()
        };
        self.document_source = source;
        self.mode = Mode::Diff;
    }

    /// Compare two marked rows directly as a static unified diff.
    fn open_two_object_diff(&mut self, first: DynamicObject, second: DynamicObject) {
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            let (Some(mut left), Some(mut right)) =
                (crate::helm::decode(&first), crate::helm::decode(&second))
            else {
                self.flash_warn("could not decode Helm release revision");
                return;
            };
            let mut left_ns = first.metadata.namespace.clone().unwrap_or_default();
            let mut right_ns = second.metadata.namespace.clone().unwrap_or_default();
            if left.name == right.name && left_ns == right_ns && left.revision > right.revision {
                std::mem::swap(&mut left, &mut right);
                std::mem::swap(&mut left_ns, &mut right_ns);
            }
            let show_ns = left_ns != right_ns || (!left_ns.is_empty() && self.all_namespaces());
            let format_helm = |ns: &str, rel: &crate::helm::Release, with_ns: bool| {
                if with_ns && !ns.is_empty() {
                    format!("{ns}/{} v{}", rel.name, rel.revision)
                } else {
                    format!("{} v{}", rel.name, rel.revision)
                }
            };
            let left_label = format_helm(&left_ns, &left, show_ns);
            let right_label = format_helm(&right_ns, &right, show_ns);
            let left_header = format_helm(&left_ns, &left, !left_ns.is_empty());
            let right_header = format_helm(&right_ns, &right, !right_ns.is_empty());
            let title = if left.name == right.name && left_ns == right_ns {
                format!(
                    "{} — diff (v{} → v{})",
                    left.name, left.revision, right.revision
                )
            } else {
                format!("diff ({left_label} → {right_label})")
            };
            let (lines, identical) = unified_diff_lines(
                &left_header,
                &right_header,
                &helm_diffable_doc(&left),
                &helm_diffable_doc(&right),
            );
            self.set_return_mode();
            self.detail = Scrollable {
                wrap: self.detail.wrap,
                title,
                lines: lines.into(),
                ..Default::default()
            };
            self.mode = Mode::Diff;
            if identical {
                self.set_flash(format!("no diff: {left_label} matches {right_label}"));
            }
            return;
        }

        let mut left = first;
        let mut right = second;
        if self.workloads.is_none()
            && let Some(kind) = &self.kind
        {
            stamp_type_meta(&mut left, kind);
            stamp_type_meta(&mut right, kind);
        }
        let left_ns = left.metadata.namespace.as_deref().unwrap_or("");
        let right_ns = right.metadata.namespace.as_deref().unwrap_or("");
        let mixed_kinds = left.types.as_ref().map(|t| t.kind.as_str())
            != right.types.as_ref().map(|t| t.kind.as_str());
        let show_ns = left_ns != right_ns || (!left_ns.is_empty() && self.all_namespaces());
        let left_label = object_diff_label(&left, show_ns, mixed_kinds);
        let right_label = object_diff_label(&right, show_ns, mixed_kinds);
        let left_header = object_diff_label(&left, !left_ns.is_empty(), mixed_kinds);
        let right_header = object_diff_label(&right, !right_ns.is_empty(), mixed_kinds);
        let title = format!("diff ({left_label} → {right_label})");
        let (lines, identical) = unified_diff_lines(
            &left_header,
            &right_header,
            &diffable_yaml(left),
            &diffable_yaml(right),
        );
        self.set_return_mode();
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            title,
            lines: lines.into(),
            ..Default::default()
        };
        self.mode = Mode::Diff;
        if identical {
            self.set_flash(format!("no diff: {left_label} matches {right_label}"));
        }
    }

    /// `:diff @<context> [namespace]` — fetch the selected object's counterpart
    /// from another kubeconfig context (or another namespace in the current
    /// context) off-thread and render a static unified diff.
    pub(super) fn open_diff_command(&mut self, args: &str) {
        let target = match parse_cross_diff_args(args) {
            Ok(target) => target,
            Err(message) => {
                self.flash_warn(message);
                return;
            }
        };
        let Some(obj) = self.selected() else {
            self.flash_warn("no selection to diff");
            return;
        };
        let current_ctx = self.cluster.context.clone();
        let same_context = target.context == current_ctx;
        if !same_context && !self.all_contexts.iter().any(|c| c == &target.context) {
            self.flash_warn(&format!("unknown context '{}'", target.context));
            return;
        }

        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            self.open_cross_diff_helm(obj, target, same_context);
            return;
        }

        let Some(kind) = self.kind.clone() else {
            self.flash_warn("no resource kind to diff");
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        if name.is_empty() {
            self.flash_warn("selected object has no name");
            return;
        }
        let (local_ns, target_ns) = if kind.namespaced {
            let local_ns = obj.metadata.namespace.clone().unwrap_or_default();
            let target_ns = target.namespace.clone().unwrap_or_else(|| local_ns.clone());
            if target_ns.is_empty() {
                self.flash_warn(
                    "selected object has no namespace; pass :diff @<context> <namespace>",
                );
                return;
            }
            (local_ns, target_ns)
        } else {
            if target.namespace.is_some() {
                self.flash_warn(&format!(
                    "{} is cluster-scoped; omit the namespace",
                    kind.ar.kind
                ));
                return;
            }
            (String::new(), String::new())
        };
        if same_context && (!kind.namespaced || target_ns == local_ns) {
            self.flash_warn(&format!(
                "already viewing {name} in '{}'; specify another context or namespace",
                target.context
            ));
            return;
        }

        let local_label = context_object_label(&current_ctx, &local_ns, &name);
        let remote_label = context_object_label(&target.context, &target_ns, &name);
        let title = format!("{name} — diff ({local_label} → {remote_label})");
        let mut local_obj = obj;
        stamp_type_meta(&mut local_obj, &kind);
        let local_yaml = diffable_yaml(local_obj);

        self.set_return_mode();
        self.cross_diff_request = self.cross_diff_request.wrapping_add(1);
        let request = self.cross_diff_request;
        let epoch = self.context_epoch;
        let generation = self.generation;
        let claim = self.claim_status(format!("diffing {name} against {}…", target.context));
        self.cross_diff_claim = Some(claim);
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            title: format!("{title} (loading…)"),
            lines: vec![format!("Fetching {remote_label}…")].into(),
            ..Default::default()
        };
        self.mode = Mode::Diff;

        let tx = self.tx.clone();
        let target_ctx = target.context;
        let allow_v1_client_cert = self.cluster.allow_v1_client_cert;
        let no_tls_resumption = self.cluster.no_tls_resumption;
        let local_client = same_context.then(|| self.cluster.client.clone());
        #[cfg(test)]
        let connector = self.cross_diff_connector.clone();

        self.cross_diff_task = Some(tokio::spawn(async move {
            let fut = async {
                let (client, remote_kind) = match local_client {
                    Some(client) => (client, kind.clone()),
                    None => {
                        let remote_cluster = {
                            #[cfg(test)]
                            {
                                match connector {
                                    Some(connect) => connect(target_ctx.clone()).await,
                                    None => {
                                        Cluster::connect_context(
                                            &target_ctx,
                                            allow_v1_client_cert,
                                            no_tls_resumption,
                                        )
                                        .await
                                    }
                                }
                            }
                            #[cfg(not(test))]
                            {
                                Cluster::connect_context(
                                    &target_ctx,
                                    allow_v1_client_cert,
                                    no_tls_resumption,
                                )
                                .await
                            }
                        }
                        .map_err(|e| {
                            format!(
                                "connecting to {target_ctx} failed: {}",
                                sanitize_diff_error(&format!("{e:#}"))
                            )
                        })?;
                        let remote_kind = resolve_counterpart_kind(&remote_cluster, &kind)
                            .ok_or_else(|| {
                                format!("{} not found in context '{target_ctx}'", kind.title())
                            })?;
                        (remote_cluster.client, remote_kind)
                    }
                };
                let api = remote_kind.api(client, &target_ns);
                let mut remote_obj = api.get(&name).await.map_err(|e| match &e {
                    kube::Error::Api(status) if status.code == 404 => {
                        format!("{remote_label} not found")
                    }
                    _ => format!(
                        "reading {remote_label} failed: {}",
                        sanitize_diff_error(&e.to_string())
                    ),
                })?;
                stamp_type_meta(&mut remote_obj, &remote_kind);
                let remote_yaml = diffable_yaml(remote_obj);
                let (lines, identical) =
                    unified_diff_lines(&local_label, &remote_label, &local_yaml, &remote_yaml);
                let summary = format!("no diff: {local_label} matches {remote_label}");
                Ok(CrossDiffOutcome {
                    lines,
                    identical,
                    summary,
                })
            };
            let result = match tokio::time::timeout(CROSS_DIFF_TIMEOUT, fut).await {
                Ok(res) => res,
                Err(_) => Err(format!("timed out reading {remote_label}")),
            };
            let _ = tx
                .send(Msg::CrossDiff {
                    epoch,
                    generation,
                    request,
                    claim,
                    title,
                    result,
                })
                .await;
        }));
    }

    fn open_cross_diff_helm(
        &mut self,
        obj: DynamicObject,
        target: CrossDiffTarget,
        same_context: bool,
    ) {
        let Some(local_rel) = crate::helm::decode(&obj) else {
            self.flash_warn("could not decode this Helm release revision");
            return;
        };
        let release_name = if !local_rel.name.is_empty() {
            local_rel.name.clone()
        } else {
            crate::helm::release_name(&obj)
                .unwrap_or_default()
                .to_string()
        };
        if release_name.is_empty() || release_name.contains([',', '=', ' ', '\t', '\n', '\r']) {
            self.flash_warn("selected Helm release has no valid name");
            return;
        }
        let local_ns = obj.metadata.namespace.clone().unwrap_or_default();
        let target_ns = target.namespace.clone().unwrap_or_else(|| local_ns.clone());
        if target_ns.is_empty() {
            self.flash_warn("selected release has no namespace; pass :diff @<context> <namespace>");
            return;
        }
        if same_context && target_ns == local_ns && self.kind_plural == "helm" {
            self.flash_warn(&format!(
                "already viewing {release_name} in '{}'; specify another context or namespace",
                target.context
            ));
            return;
        }

        let current_ctx = self.cluster.context.clone();
        let local_label = format!(
            "{}/{local_ns}/{} v{}",
            current_ctx, release_name, local_rel.revision
        );
        let remote_target = format!("{}/{target_ns}/{release_name}", target.context);
        let title = format!("{release_name} — diff ({local_label} → {remote_target})");
        let local_doc = helm_diffable_doc(&local_rel);

        self.set_return_mode();
        self.cross_diff_request = self.cross_diff_request.wrapping_add(1);
        let request = self.cross_diff_request;
        let epoch = self.context_epoch;
        let generation = self.generation;
        let claim = self.claim_status(format!(
            "diffing {release_name} against {}…",
            target.context
        ));
        self.cross_diff_claim = Some(claim);
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            title: format!("{title} (loading…)"),
            lines: vec![format!("Fetching {remote_target}…")].into(),
            ..Default::default()
        };
        self.mode = Mode::Diff;

        let tx = self.tx.clone();
        let target_ctx = target.context;
        let allow_v1_client_cert = self.cluster.allow_v1_client_cert;
        let no_tls_resumption = self.cluster.no_tls_resumption;
        let local_client =
            same_context.then(|| (self.cluster.client.clone(), self.cluster.resolve("secrets")));
        #[cfg(test)]
        let connector = self.cross_diff_connector.clone();

        self.cross_diff_task = Some(tokio::spawn(async move {
            let fut = async {
                let (client, secrets_kind) = match local_client {
                    Some((client, Some(kind))) => (client, kind),
                    Some((_, None)) => return Err("secrets kind unavailable".to_string()),
                    None => {
                        let remote_cluster = {
                            #[cfg(test)]
                            {
                                match connector {
                                    Some(connect) => connect(target_ctx.clone()).await,
                                    None => {
                                        Cluster::connect_context(
                                            &target_ctx,
                                            allow_v1_client_cert,
                                            no_tls_resumption,
                                        )
                                        .await
                                    }
                                }
                            }
                            #[cfg(not(test))]
                            {
                                Cluster::connect_context(
                                    &target_ctx,
                                    allow_v1_client_cert,
                                    no_tls_resumption,
                                )
                                .await
                            }
                        }
                        .map_err(|e| {
                            format!(
                                "connecting to {target_ctx} failed: {}",
                                sanitize_diff_error(&format!("{e:#}"))
                            )
                        })?;
                        let secrets_kind = remote_cluster.resolve("secrets").ok_or_else(|| {
                            format!("secrets not found in context '{target_ctx}'")
                        })?;
                        (remote_cluster.client, secrets_kind)
                    }
                };
                let api = secrets_kind.api(client, &target_ns);
                let params = ListParams::default()
                    .labels(&format!("owner=helm,name={release_name}"))
                    .fields("type=helm.sh/release.v1");
                let list = api.list(&params).await.map_err(|e| {
                    format!(
                        "reading {remote_target} failed: {}",
                        sanitize_diff_error(&e.to_string())
                    )
                })?;
                let latest = list
                    .items
                    .into_iter()
                    .max_by_key(|s| crate::helm::revision(s).unwrap_or(0))
                    .ok_or_else(|| {
                        format!(
                            "Helm release '{release_name}' not found in {target_ctx}/{target_ns}"
                        )
                    })?;
                let remote_rel = crate::helm::decode(&latest)
                    .ok_or_else(|| format!("could not decode Helm release in {remote_target}"))?;
                let remote_label = format!(
                    "{target_ctx}/{target_ns}/{} v{}",
                    release_name, remote_rel.revision
                );
                let remote_doc = helm_diffable_doc(&remote_rel);
                let (lines, identical) =
                    unified_diff_lines(&local_label, &remote_label, &local_doc, &remote_doc);
                let summary = format!("no diff: {local_label} matches {remote_label}");
                let resolved_title =
                    format!("{release_name} — diff ({local_label} → {remote_label})");
                Ok((
                    resolved_title,
                    CrossDiffOutcome {
                        lines,
                        identical,
                        summary,
                    },
                ))
            };
            let (final_title, result) = match tokio::time::timeout(CROSS_DIFF_TIMEOUT, fut).await {
                Ok(Ok((resolved_title, outcome))) => (resolved_title, Ok(outcome)),
                Ok(Err(error)) => (title, Err(error)),
                Err(_) => (title, Err(format!("timed out reading {remote_target}"))),
            };
            let _ = tx
                .send(Msg::CrossDiff {
                    epoch,
                    generation,
                    request,
                    claim,
                    title: final_title,
                    result,
                })
                .await;
        }));
    }

    pub(super) fn cancel_cross_diff(&mut self) {
        self.cross_diff_request = self.cross_diff_request.wrapping_add(1);
        if let Some(task) = self.cross_diff_task.take() {
            task.abort();
        }
        if let Some(claim) = self.cross_diff_claim.take() {
            self.clear_claimed_status(claim);
        }
    }

    pub(super) fn finish_cross_diff(
        &mut self,
        epoch: u64,
        generation: u64,
        request: u64,
        claim: StatusClaim,
        title: String,
        result: Result<CrossDiffOutcome, String>,
    ) {
        if epoch != self.context_epoch
            || generation != self.generation
            || request != self.cross_diff_request
            || !self.mode_or_under_overlay(Mode::Diff)
        {
            self.clear_claimed_status(claim);
            return;
        }
        self.cross_diff_task = None;
        self.cross_diff_claim = None;
        match result {
            Ok(CrossDiffOutcome {
                lines,
                identical,
                summary,
            }) => {
                self.detail.title = title;
                self.detail.replace_lines(lines.into());
                if identical {
                    self.set_claimed_status(claim, summary, false);
                } else {
                    self.clear_claimed_status(claim);
                }
            }
            Err(error) => {
                self.detail.title = title;
                self.detail
                    .replace_lines(vec![format!("Diff failed: {error}")].into());
                self.set_claimed_status(claim, error, true);
            }
        }
    }

    /// Live Events for the selected object, filtered by object UID when
    /// available. Uses the discovered `events` resource, so core/v1 Events are
    /// preferred but events.k8s.io clusters still work.
    pub(super) fn open_events(&mut self) {
        let Some(obj) = self.selected_ref() else {
            self.flash_warn("no selection for events");
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let uid = obj.metadata.uid.clone().filter(|u| !u.is_empty());
        self.open_events_for(name, ns, uid);
    }

    /// Live Events for an object identified by coordinates (rather than the
    /// current table selection), so the explain view can open the event stream
    /// for a blocking pod. `uid` scopes precisely when known; otherwise we fall
    /// back to a name(+namespace) selector.
    pub(super) fn open_events_for(&mut self, name: String, ns: String, uid: Option<String>) {
        self.set_return_mode();
        let Some(kind) = self.cluster.resolve("events") else {
            self.flash_warn("events kind unavailable");
            return;
        };

        let title = format!("{name} — events");
        let field = if kind.ar.group == "events.k8s.io" {
            "regarding"
        } else {
            "involvedObject"
        };
        let selector = uid
            .as_ref()
            .filter(|uid| !uid.is_empty())
            .map(|uid| format!("{field}.uid={uid}"))
            .unwrap_or_else(|| {
                let mut parts = vec![format!("{field}.name={name}")];
                if !ns.is_empty() {
                    parts.push(format!("{field}.namespace={ns}"));
                }
                parts.join(",")
            });

        self.stop_event_stream();
        let genr = self.event_gen;
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            ..Default::default()
        };
        self.show_events(title.clone(), vec![EventLine::status("loading events…")]);
        self.flash = format!("events: {name}");
        self.flash_err = false;
        self.mode = Mode::Events;

        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let ar = kind.ar.clone();
        let namespaced = kind.namespaced;
        let watch_ns = ns;
        let is_events_v1 = ar.group == "events.k8s.io";
        let handle = tokio::spawn(async move {
            let api = crate::k8s::dynamic_api(client, &ar, namespaced, &watch_ns);
            let cfg = watcher::Config::default().any_semantic().fields(&selector);
            let mut stream = watcher(api, cfg).boxed();
            let mut items: HashMap<String, DynamicObject> = HashMap::new();

            while let Some(event) = stream.next().await {
                match event {
                    Ok(watcher::Event::Init) => {
                        items.clear();
                        continue;
                    }
                    Ok(watcher::Event::InitApply(obj)) => {
                        items.insert(row_key(&obj), obj);
                        continue;
                    }
                    Ok(watcher::Event::Apply(obj)) => {
                        items.insert(row_key(&obj), obj);
                    }
                    Ok(watcher::Event::Delete(obj)) => {
                        items.remove(&row_key(&obj));
                    }
                    Ok(watcher::Event::InitDone) => {}
                    // Self-healing desync (410 Expired) — the watcher
                    // re-lists on its own; don't scribble an error line
                    // over the events document.
                    Err(e) if crate::k8s::watch_error_is_benign(&e) => continue,
                    Err(e) => {
                        let _ = tx
                            .send(Msg::Events {
                                generation: genr,
                                title: title.clone(),
                                lines: vec![EventLine::status(format!("error: {e}"))],
                            })
                            .await;
                        continue;
                    }
                }

                if !send_event_snapshot(&tx, genr, &title, &items, is_events_v1).await {
                    break;
                }
            }
        });
        self.event_task = Some(handle);
    }

    /// Replace the events document and show it through the faults filter.
    pub(super) fn show_events(&mut self, title: String, lines: Vec<EventLine>) {
        self.events_title = title;
        self.events_doc = lines;
        self.render_events();
    }

    /// `Ctrl+Z` in the events view: show only events that are not `Normal`,
    /// or all of them again.
    pub(super) fn toggle_events_faults(&mut self) {
        self.events_faults_only = !self.events_faults_only;
        self.render_events();
    }

    fn render_events(&mut self) {
        let mut title = self.events_title.clone();
        let lines: Vec<String> = if self.events_faults_only {
            title.push_str(" [faults]");
            let mut lines: Vec<String> = self
                .events_doc
                .iter()
                .filter(|line| !line.normal)
                .map(|line| line.text.clone())
                .collect();
            if lines.len() == 1 && self.events_doc.len() > 1 {
                lines.push("(no events other than Normal)".into());
            }
            lines
        } else {
            self.events_doc
                .iter()
                .map(|line| line.text.clone())
                .collect()
        };
        self.detail.title = title;
        // Through `replace_lines`, not a direct assignment: a refreshed or
        // refiltered list can have the same line count as the one it
        // replaces, which would otherwise leave a stale search-match cache
        // behind.
        self.detail.replace_lines(lines.into());
    }

    pub(super) fn stop_event_stream(&mut self) {
        self.event_gen += 1;
        if let Some(task) = self.event_task.take() {
            task.abort();
        }
    }
}

/// Render an object as YAML cleaned for a readable side-by-side: no
/// managedFields, no last-applied annotation (it *is* one of the sides), and
/// no resourceVersion (it differs on every change — pure noise in a diff).
pub(super) fn diffable_yaml(mut obj: DynamicObject) -> String {
    if let Some(ann) = obj.metadata.annotations.as_mut() {
        ann.remove("kubectl.kubernetes.io/last-applied-configuration");
    }
    obj.metadata.managed_fields = None;
    obj.metadata.resource_version = None;
    serde_yaml::to_string(&obj).unwrap_or_default()
}

/// Unified-diff lines (`-`/`+`/` ` prefixed) between two documents.
pub(super) fn diff_lines(before: &str, after: &str) -> Vec<String> {
    use similar::{ChangeTag, TextDiff};
    let diff = TextDiff::from_lines(before, after);
    diff.iter_all_changes()
        .map(|change| {
            let sign = match change.tag() {
                ChangeTag::Delete => '-',
                ChangeTag::Insert => '+',
                ChangeTag::Equal => ' ',
            };
            format!("{sign}{}", change.value().trim_end_matches('\n'))
        })
        .collect()
}

/// Unified-diff lines prefixed with `---`/`+++` headers, plus whether the two
/// documents were byte-identical.
pub(super) fn unified_diff_lines(
    left_header: &str,
    right_header: &str,
    before: &str,
    after: &str,
) -> (Vec<String>, bool) {
    let body = diff_lines(before, after);
    let identical = body.iter().all(|l| l.starts_with(' '));
    let mut lines = Vec::with_capacity(body.len() + 2);
    lines.push(format!("--- {left_header}"));
    lines.push(format!("+++ {right_header}"));
    lines.extend(body);
    (lines, identical)
}

/// Render a decoded Helm release revision as a diffable document containing
/// both its user-supplied values and its rendered manifest.
fn helm_diffable_doc(rel: &crate::helm::Release) -> String {
    let mut out = String::new();
    out.push_str("# values\n");
    let values = if rel.config.is_null() {
        "{}\n".to_string()
    } else {
        serde_yaml::to_string(&rel.config).unwrap_or_default()
    };
    out.push_str(values.trim_end());
    out.push_str("\n\n# manifest\n");
    if !rel.manifest.trim().is_empty() {
        out.push_str(rel.manifest.trim_end());
        out.push('\n');
    }
    out
}

fn stamp_type_meta(obj: &mut DynamicObject, kind: &Kind) {
    if obj.types.is_none() {
        obj.types = Some(TypeMeta {
            api_version: kind.ar.api_version.clone(),
            kind: kind.ar.kind.clone(),
        });
    }
}

fn object_diff_label(obj: &DynamicObject, include_namespace: bool, include_kind: bool) -> String {
    let name = obj.metadata.name.as_deref().unwrap_or("<unnamed>");
    let base = match obj
        .metadata
        .namespace
        .as_deref()
        .filter(|ns| !ns.is_empty())
    {
        Some(ns) if include_namespace => format!("{ns}/{name}"),
        _ => name.to_string(),
    };
    if include_kind
        && let Some(kind) = obj
            .types
            .as_ref()
            .map(|t| t.kind.as_str())
            .filter(|k| !k.is_empty())
    {
        format!("{kind}/{base}")
    } else {
        base
    }
}

fn context_object_label(context: &str, namespace: &str, name: &str) -> String {
    if namespace.is_empty() {
        format!("{context}/{name}")
    } else {
        format!("{context}/{namespace}/{name}")
    }
}

pub(super) fn parse_cross_diff_args(args: &str) -> Result<CrossDiffTarget, &'static str> {
    let words: Vec<&str> = args.split_whitespace().collect();
    let Some(first) = words.first().copied() else {
        return Err("usage: :diff @<context> [namespace]");
    };
    let Some(context) = first.strip_prefix('@').filter(|c| !c.is_empty()) else {
        return Err("usage: :diff @<context> [namespace]");
    };
    if words.len() > 2 {
        return Err("usage: :diff @<context> [namespace]");
    }
    let namespace = match words.get(1).copied() {
        None => None,
        Some(ns) if ns.starts_with('@') => {
            return Err("usage: :diff @<context> [namespace]");
        }
        Some(ns) if ns.eq_ignore_ascii_case("all") || ns == "*" => {
            return Err("specify a concrete namespace for :diff @<context> <namespace>");
        }
        Some(ns) => Some(ns.to_string()),
    };
    Ok(CrossDiffTarget {
        context: context.to_string(),
        namespace,
    })
}

fn resolve_counterpart_kind(target: &Cluster, local: &Kind) -> Option<Kind> {
    let mut matches: Vec<&Kind> = target
        .discovered_resources()
        .iter()
        .map(|r| &r.kind)
        .filter(|k| {
            k.ar.group.eq_ignore_ascii_case(&local.ar.group)
                && k.ar.plural.eq_ignore_ascii_case(&local.ar.plural)
        })
        .collect();
    if let Some(exact) = matches
        .iter()
        .find(|k| k.ar.version.eq_ignore_ascii_case(&local.ar.version))
    {
        return Some((*exact).clone());
    }
    if let Some(first) = matches.pop() {
        return Some(first.clone());
    }
    target.resolve_in_group(&local.ar.kind, &local.ar.group)
}

fn sanitize_diff_error(raw: &str) -> String {
    let redacted = crate::redact::text(raw);
    let clean = crate::diagnostics::printable(&redacted);
    let first = clean.lines().next().unwrap_or(&clean).trim();
    crate::text::ellipsize(first, 200)
}

/// Render one Secret `data` entry as stringData-style YAML lines: single-line
/// values inline (`key: value`), multiline ones as a literal block (`key: |`).
/// Values that aren't valid base64 or don't decode to UTF-8 text (TLS certs
/// in DER, random binary) get a placeholder instead of mojibake.
fn decoded_secret_entry(key: &str, value: &Value) -> Vec<String> {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;

    let Some(b64) = value.as_str() else {
        return vec![format!("{key}: <not a string>")];
    };
    let Ok(bytes) = BASE64.decode(b64) else {
        return vec![format!("{key}: <invalid base64>")];
    };
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => return vec![format!("{key}: <binary: {} bytes>", e.as_bytes().len())],
    };
    let text = text.trim_end_matches('\n');
    if text.contains('\n') {
        let mut lines = vec![format!("{key}: |")];
        lines.extend(text.lines().map(|l| format!("  {l}")));
        lines
    } else {
        vec![format!("{key}: {text}")]
    }
}

pub(super) fn kubectl_describe_message(
    generation: u64,
    claim: crate::store::StatusClaim,
    name: &str,
    yaml: Option<Vec<String>>,
    output: std::io::Result<std::process::Output>,
) -> Msg {
    let title = if yaml.is_none() {
        format!("{name} — describe (kubectl fallback)")
    } else {
        format!("{name} — describe")
    };
    let error = match output {
        Ok(out) if out.status.success() => {
            return Msg::DescribeReady {
                generation,
                claim,
                title,
                lines: String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(String::from)
                    .collect(),
                warn: None,
            };
        }
        Ok(out) => format!(
            "kubectl describe failed ({})",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("error")
        ),
        Err(error) => format!("kubectl describe could not start: {error}"),
    };
    match yaml {
        Some(lines) => Msg::DescribeReady {
            generation,
            claim,
            title: format!("{name} — YAML"),
            lines,
            warn: Some(format!("{error}; showing YAML")),
        },
        None => Msg::DescribeReady {
            generation,
            claim,
            title,
            lines: vec![format!("Describe failed: {error}")],
            warn: Some(error),
        },
    }
}

pub(super) fn decoded_secret_lines(obj: &DynamicObject) -> Vec<String> {
    let Some(data) = obj
        .data
        .get("data")
        .and_then(Value::as_object)
        .filter(|data| !data.is_empty())
    else {
        return vec!["secret has no data".into()];
    };
    data.iter()
        .flat_map(|(key, value)| decoded_secret_entry(key, value))
        .collect()
}
