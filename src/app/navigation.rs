use super::*;

impl App {
    pub(super) fn retain_filter_selectors(&mut self) {
        let parsed = self.parsed_filter();
        let mut selectors = Vec::new();
        if let Some(labels) = parsed.labels() {
            selectors.push(format!("-l '{labels}'"));
        }
        if let Some(fields) = parsed.fields() {
            selectors.push(format!("-f '{fields}'"));
        }
        drop(parsed);
        self.filter = selectors.join(" ");
    }

    pub(super) fn drill(&mut self) {
        let Some(obj) = self.selected() else { return };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();

        let group = self.kind.as_ref().map_or("", |k| k.ar.group.as_str());
        if self.kind_plural == ns_resources::VIEW && self.ns_resources_active() {
            self.drill_into_ns_resource(&obj);
            return;
        }
        if self.kind_plural == api_resources::VIEW && self.api_resources_active() {
            self.drill_into_api_resource(&obj);
            return;
        }
        if let Some(drill) = crate::views::builtin_drill(group, &self.kind_plural) {
            use crate::views::BuiltinDrill;
            match drill {
                BuiltinDrill::Namespaces => self.drill_into_namespace(&name),
                BuiltinDrill::Nodes => self.drill_to_pods(
                    String::new(),
                    None,
                    Some(format!("spec.nodeName={name}")),
                    format!("node/{name}"),
                ),
                BuiltinDrill::WorkloadPods => match label_selector(&obj, "matchLabels") {
                    Some(sel) => self.drill_to_pods(
                        ns,
                        Some(sel),
                        None,
                        format!("{}/{name}", trim_s(&self.kind_plural)),
                    ),
                    None => self.flash_warn("no pod selector on this object"),
                },
                BuiltinDrill::Services => match label_selector(&obj, "selector") {
                    Some(sel) => self.drill_to_pods(ns, Some(sel), None, format!("svc/{name}")),
                    None => self.flash_warn("service has no selector"),
                },
                BuiltinDrill::Rbac => self.open_rbac_object(&obj),
                BuiltinDrill::Pods => self.open_containers(&obj),
                BuiltinDrill::NsResources | BuiltinDrill::ApiResources => self.open_detail(),
                BuiltinDrill::CronJobs => self.drill_into_cronjob_jobs(&obj),
                BuiltinDrill::Crds => self.drill_into_crd(&obj),
                BuiltinDrill::Helm => self.drill_into_helm_history(&obj),
                BuiltinDrill::HelmHistory => self.open_helm_values(&obj),
                BuiltinDrill::RolloutHistory => self.open_rollout_diff(&obj),
                BuiltinDrill::HelmReleases => self.drill_into_helmrelease(&obj),
            }
            return;
        }
        match self.kind_plural.as_str() {
            "applications" | "applicationsets"
                if self.argocd_kind() && self.configured_drill().is_none() =>
            {
                self.show_argocd(obj)
            }
            "resourcesets" | "fluxinstances"
                if self.flux_operator_kind() && self.configured_drill().is_none() =>
            {
                self.open_gitops()
            }
            _ => {
                if let Some(drill) = self.configured_drill() {
                    self.drill_configured(&obj, &drill);
                } else if self.kind_plural == "machinedeployments"
                    && self
                        .kind
                        .as_ref()
                        .is_some_and(|k| k.ar.group == "cluster.x-k8s.io")
                {
                    match label_selector(&obj, "matchLabels") {
                        Some(sel) => self.drill_to(
                            "machines.cluster.x-k8s.io",
                            ns,
                            Some(sel),
                            None,
                            format!("machinedeployment/{name}"),
                        ),
                        None => self.flash_warn("no machine selector on this object"),
                    }
                } else if let Some(pointer) = self.node_pointer() {
                    self.show_node_at(&pointer);
                } else {
                    self.open_detail();
                }
            }
        }
    }

    pub(crate) fn node_pointer(&self) -> Option<String> {
        let ar = &self.kind.as_ref()?.ar;
        crate::views::node_pointer(&self.user_views, ar, self.view_namespace()).map(str::to_string)
    }

    pub(crate) fn configured_drill(&self) -> Option<crate::views::Drill> {
        let ar = &self.kind.as_ref()?.ar;
        crate::views::drill_for(&self.user_views, ar, self.view_namespace()).map(Cow::into_owned)
    }

    fn drill_configured(&mut self, obj: &DynamicObject, drill: &crate::views::Drill) {
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let scope = format!("{}/{name}", trim_s(&self.kind_plural));
        self.drill_to(
            &drill.kind,
            ns,
            drill.labels_for(obj),
            drill.fields_for(obj),
            scope,
        );
    }

    pub(super) fn drop_owner_scope(&mut self) {
        if self.owner.take().is_some() {
            self.scope_label = None;
        }
    }

    pub(super) fn select_resource_namespace(&mut self) {
        let Some(obj) = self.selected() else {
            self.flash_warn("no resource selected");
            return;
        };
        let Some(ns) = obj.metadata.namespace.filter(|ns| !ns.is_empty()) else {
            self.flash_warn("resource has no namespace");
            return;
        };
        if self.namespace == ns && self.owner.is_none() {
            self.set_flash(format!("namespace: {ns}"));
            return;
        }
        self.set_namespace(ns);
    }

    pub(super) fn drill_into_cronjob_jobs(&mut self, obj: &DynamicObject) {
        let Some(jobs) = self.cluster.resolve("jobs") else {
            self.flash_warn("jobs kind unavailable");
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        self.push_frame();
        self.kind = Some(jobs);
        self.kind_plural = "jobs".into();
        self.namespace = ns;
        self.labels = None;
        self.fields = None;
        self.owner = Some(OwnerScope {
            kind: "CronJob".into(),
            name: name.clone(),
            uid: obj.metadata.uid.clone(),
        });
        self.scope_label = Some(format!("cronjob/{name}"));
        self.retain_filter_selectors();
        self.reset_sort();
        self.table_state.select(Some(0));
        self.flash = format!("↳ jobs of {name}");
        self.flash_err = false;
        self.start_watch();
    }

    pub(super) fn drill_into_helmrelease(&mut self, obj: &DynamicObject) {
        let Some(secrets) = self.cluster.resolve("secrets") else {
            self.flash_warn("secrets kind unavailable");
            return;
        };
        let (release, ns) = crate::helm::helmrelease_storage(obj);
        if release.is_empty() {
            self.flash_warn("HelmRelease has no resolvable release name");
            return;
        }
        self.push_frame();
        self.kind = Some(secrets);
        self.kind_plural = "helmhistory".into();
        self.namespace = ns;
        self.labels = Some(format!("owner=helm,name={release}"));
        self.fields = Some("type=helm.sh/release.v1".into());
        self.owner = None;
        self.scope_label = Some(format!("helm/{release}"));
        self.retain_filter_selectors();
        self.reset_sort();
        self.table_state.select(Some(0));
        self.flash = format!("↳ {release} history");
        self.flash_err = false;
        self.start_watch();
    }

    pub(super) fn drill_into_helm_history(&mut self, obj: &DynamicObject) {
        let Some(release) = crate::helm::release_name(obj) else {
            self.flash_warn("not a Helm release secret");
            return;
        };
        let release = release.to_string();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        self.push_frame();
        self.kind_plural = "helmhistory".into();
        self.namespace = ns;
        self.labels = Some(format!("owner=helm,name={release}"));
        self.fields = Some("type=helm.sh/release.v1".into());
        self.owner = None;
        self.scope_label = Some(format!("helm/{release}"));
        self.retain_filter_selectors();
        self.reset_sort();
        self.table_state.select(Some(0));
        self.flash = format!("↳ {release} history");
        self.flash_err = false;
        self.start_watch();
    }

    pub(super) fn open_helm_values(&mut self, obj: &DynamicObject) {
        self.set_return_mode();
        let Some(rel) = crate::helm::decode(obj) else {
            self.flash_warn("could not decode this Helm release revision");
            return;
        };
        let yaml = serde_yaml::to_string(&rel.config).unwrap_or_else(|e| format!("# error: {e}"));
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            title: format!("{} v{} — values", rel.name, rel.revision),
            yaml: true,
            lines: yaml.lines().map(String::from).collect(),
            ..Default::default()
        };
        self.mode = Mode::Detail;
    }

    pub(super) fn drill_into_crd(&mut self, obj: &DynamicObject) {
        let d = &obj.data;
        let group = d
            .pointer("/spec/group")
            .and_then(Value::as_str)
            .unwrap_or("");
        let plural = d
            .pointer("/spec/names/plural")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ckind = d
            .pointer("/spec/names/kind")
            .and_then(Value::as_str)
            .unwrap_or("");
        let scope = d
            .pointer("/spec/scope")
            .and_then(Value::as_str)
            .unwrap_or("Namespaced");
        if plural.is_empty() {
            self.flash_warn("CRD has no plural name");
            return;
        }

        let key = if group.is_empty() {
            plural.to_string()
        } else {
            format!("{plural}.{group}")
        };
        let kind = self.cluster.resolve(&key).or_else(|| {
            let version = crd_served_version(d)?;
            Some(Kind {
                ar: ApiResource {
                    api_version: if group.is_empty() {
                        version.clone()
                    } else {
                        format!("{group}/{version}")
                    },
                    group: group.to_string(),
                    version,
                    kind: ckind.to_string(),
                    plural: plural.to_string(),
                },
                namespaced: scope.eq_ignore_ascii_case("Namespaced"),
                scalable: false,
            })
        });
        let Some(kind) = kind else {
            self.flash_warn("could not resolve CRD's resource (no served version?)");
            return;
        };

        let crd_name = obj.metadata.name.clone().unwrap_or_default();
        self.crd_views
            .entry(kind.resource_key())
            .or_insert_with(|| crate::views::printer_columns_view(d, &kind.ar.version));
        self.push_frame();
        self.kind_plural = kind.ar.plural.to_lowercase();
        self.kind = Some(kind);
        self.namespace = String::new();
        self.labels = None;
        self.fields = None;
        self.owner = None;
        self.scope_label = Some(format!("crd/{crd_name}"));
        self.retain_filter_selectors();
        self.reset_sort();
        self.table_state.select(Some(0));
        self.flash = format!("↳ {plural}");
        self.flash_err = false;
        self.start_watch();
    }

    pub(super) fn drill_to_pods(
        &mut self,
        ns: String,
        labels: Option<String>,
        fields: Option<String>,
        scope: String,
    ) {
        self.drill_to("pods", ns, labels, fields, scope);
    }

    pub(super) fn drill_to(
        &mut self,
        kind: &str,
        ns: String,
        labels: Option<String>,
        fields: Option<String>,
        scope: String,
    ) {
        let Some(target) = self.cluster.resolve(kind) else {
            self.flash_warn(&format!("{kind} kind unavailable"));
            return;
        };
        let plural = target.ar.plural.to_lowercase();
        self.push_frame();
        self.namespace = if target.namespaced { ns } else { String::new() };
        self.kind = Some(target);
        self.kind_plural = plural.clone();
        self.labels = labels;
        self.fields = fields;
        self.owner = None;
        self.scope_label = Some(scope);
        self.retain_filter_selectors();
        self.reset_sort();
        self.table_state.select(Some(0));
        self.flash = format!("↳ drilled into {plural}");
        self.flash_err = false;
        self.start_watch();
    }

    pub(super) fn goto_node(&mut self, node: &str, scope: String) {
        let by_name = Some(format!("metadata.name={node}"));
        self.drill_to("nodes", String::new(), None, by_name, scope);
    }

    pub(super) fn navigate_to_target(&mut self, t: &crate::explain::Target) {
        let Some(kind) = self.cluster.resolve(&t.plural) else {
            self.flash_warn(&format!("cannot resolve '{}'", t.plural));
            return;
        };
        self.push_frame();
        self.kind_plural = kind.ar.plural.to_lowercase();
        self.kind = Some(kind);
        self.namespace = t.namespace.clone().unwrap_or_default();
        self.labels = None;
        self.fields = Some(format!("metadata.name={}", t.name));
        self.owner = None;
        self.scope_label = Some(t.name.clone());
        self.retain_filter_selectors();
        self.reset_sort();
        self.table_state.select(Some(0));
        self.mode = Mode::Table;
        self.start_watch();
    }

    fn drill_into_namespace(&mut self, name: &str) {
        let Some(pods) = self.cluster.resolve("pods") else {
            self.flash_warn("pods kind unavailable");
            return;
        };
        self.push_frame();
        self.kind = Some(pods);
        self.kind_plural = "pods".into();
        self.labels = None;
        self.fields = None;
        self.owner = None;
        self.scope_label = None;
        self.filter.clear();
        self.reset_sort();
        self.set_namespace(name.to_string());
    }

    pub(super) fn set_namespace_and_return(&mut self, name: &str) {
        if namespace_patterns::is_pattern(&normalize_ns(name)) {
            self.resolve_namespace_pattern(
                normalize_ns(name),
                NamespacePatternAction::Resource("namespaces".into()),
            );
            return;
        }
        self.prepare_namespace_return();
        self.set_namespace(name.to_string());
    }

    pub(super) fn prepare_namespace_return(&mut self) {
        if let Some(f) = self.stack.pop() {
            self.restore(f);
        } else if let Some(pods) = self.cluster.resolve("pods") {
            self.kind = Some(pods);
            self.kind_plural = "pods".into();
            self.labels = None;
            self.fields = None;
            self.owner = None;
            self.scope_label = None;
            self.filter.clear();
            self.reset_sort();
            self.table_state.select(Some(0));
        }
    }
}
