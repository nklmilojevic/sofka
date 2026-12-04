use super::*;

/// Fallback delay if the watcher backoff ever runs out of steps. `DefaultBackoff`
/// is unbounded in attempts, so this is belt and braces rather than a real path.
const NODE_PODS_BACKOFF_CEILING: Duration = Duration::from_secs(30);

enum MessageSelection {
    Unchanged,
    Restore,
    FilterReselected,
}

fn node_pods_watch_forbidden(error: &watcher::Error) -> bool {
    match error {
        watcher::Error::InitialListFailed(kube::Error::Api(status))
        | watcher::Error::WatchStartFailed(kube::Error::Api(status))
        | watcher::Error::WatchFailed(kube::Error::Api(status)) => status.is_forbidden(),
        watcher::Error::WatchError(status) => status.is_forbidden(),
        _ => false,
    }
}

impl App {
    // ----- navigation ----------------------------------------------------

    pub(super) fn apply_resource_query(&mut self, query: crate::filter::ResourceQuery) {
        if let Some(context) = &query.context
            && (context != &self.cluster.context || !self.cluster.connected)
        {
            let context = context.clone();
            self.switch_context(context);
            self.pending_bookmark = None;
            self.pending_workspace = None;
            self.pending_argocd_target = None;
            self.pending_argocd_return = None;
            self.pending_resource_query = Some(query);
            return;
        }
        let Some(kind) = self.cluster.resolve(&query.resource) else {
            let miss = format!("No resource matches '{}'", query.resource);
            if !self.rediscover_on_miss(rediscovery::Retry::Query(query)) {
                self.flash_warn(&miss);
            }
            return;
        };
        if let Some(ns) = &query.namespace
            && namespace_patterns::is_pattern(&normalize_ns(ns))
        {
            self.resolve_namespace_pattern(normalize_ns(ns), NamespacePatternAction::Query(query));
            return;
        }
        self.apply_resolved_resource_query(query, kind);
    }

    pub(super) fn apply_resolved_resource_query(
        &mut self,
        query: crate::filter::ResourceQuery,
        kind: Kind,
    ) {
        self.save_history_filter();
        if let Some(ns) = &query.namespace {
            self.namespace = normalize_ns(ns);
            self.note_recent_namespace(ns);
            self.remember_namespace();
        }
        self.set_root_view(kind);
        let layout_warning = match query.layout.as_deref() {
            Some(layout) => self.select_layout(layout).err(),
            None => {
                self.reset_layout();
                None
            }
        };
        self.filter = query.filter;
        self.record_history();
        self.start_watch();
        let title = match self.active_layout() {
            Some(layout) => format!("{}:{layout}", self.kind_plural),
            None => self.kind_plural.clone(),
        };
        self.set_flash(format!("Viewing {title} in {}", self.namespace_label()));
        if let Some(warning) = layout_warning {
            self.flash_warn(&warning);
        }
    }

    /// Switch the active resource kind by user input. Pushes the current view
    /// so `esc` can return.
    pub fn switch_kind(&mut self, input: &str) {
        self.switch_kind_ns(input, None);
    }

    /// Switch kind and (optionally) namespace in one move (`:deploy social`).
    /// `all`/`*` as the namespace selects all namespaces.
    pub fn switch_kind_ns(&mut self, input: &str, ns: Option<&str>) {
        if let (resource, Some(layout)) = crate::views::split_layout(input) {
            self.apply_resource_query(crate::filter::ResourceQuery {
                resource: resource.to_string(),
                namespace: ns.map(str::to_string),
                context: None,
                layout: Some(layout.to_string()),
                filter: String::new(),
            });
            return;
        }
        if let Some(ns) = ns
            && self.ns_resources_active()
            && self
                .cluster
                .resolve(input)
                .is_some_and(|k| k.ar.plural.eq_ignore_ascii_case("namespaces"))
            && self.ns_resources_refuses(ns)
        {
            return;
        }
        if let Some(ns) = ns.filter(|ns| namespace_patterns::is_pattern(&normalize_ns(ns)))
            && (self.cluster.resolve(input).is_some()
                || workloads::NAMES.contains(&input.trim().to_lowercase().as_str()))
        {
            self.resolve_namespace_pattern(
                normalize_ns(ns),
                NamespacePatternAction::Resource(input.to_string()),
            );
            return;
        }
        match self.cluster.resolve(input) {
            Some(kind) => {
                if let Some(name) = ns
                    && kind.ar.plural.eq_ignore_ascii_case("namespaces")
                {
                    if self.kind_plural == "namespaces" {
                        self.set_namespace_and_return(name);
                    } else {
                        self.set_namespace(name.to_string());
                    }
                    return;
                }
                self.save_history_filter();
                if let Some(ns) = ns {
                    self.namespace = normalize_ns(ns);
                    self.note_recent_namespace(ns);
                    self.remember_namespace();
                }
                let title = kind.title();
                self.set_root_view(kind);
                self.reset_layout();
                self.flash = if ns.is_some() {
                    format!("Viewing {title} in {}", self.namespace_label())
                } else {
                    format!("Viewing {title}")
                };
                self.flash_err = false;
                self.record_history();
                self.start_watch();
            }
            None if workloads::NAMES.contains(&input.trim().to_lowercase().as_str()) => {
                self.open_workloads(ns);
            }
            None if ns_resources::NAMES.contains(&input.trim().to_lowercase().as_str()) => {
                self.open_ns_resources(ns);
            }
            None if api_resources::NAMES.contains(&input.trim().to_lowercase().as_str()) => {
                self.open_api_resources();
            }
            None => {
                let retry = rediscovery::Retry::Kind {
                    input: input.to_string(),
                    ns: ns.map(str::to_string),
                };
                if !self.rediscover_on_miss(retry) {
                    self.flash = format!("No resource matches '{}'", input.trim());
                    self.flash_err = true;
                }
            }
        }
    }

    /// Install `kind` as a fresh root view (not a drill-down): clear the
    /// breadcrumb so `esc` doesn't replay command history, drop drill
    /// selectors, and reset filter/sort/cursor. A stale selection from the
    /// previous kind (e.g. row 5 on pods) would otherwise carry over — the new
    /// view always starts with its first row selected.
    pub(super) fn set_root_view(&mut self, kind: Kind) {
        self.stack.clear();
        self.workloads = None;
        self.argocd_return = None;
        self.kind_plural = kind.ar.plural.to_lowercase();
        self.kind = Some(kind);
        self.labels = None;
        self.fields = None;
        self.owner = None;
        self.scope_label = None;
        self.filter.clear();
        self.reset_sort();
        self.table_state.select(Some(0));
    }

    /// Open the Helm release list (`:helm`): one row per release at its
    /// latest revision, like `helm list`. Backed by the `secrets` kind
    /// scoped to Helm's own storage labels/type — see `crate::helm` and the
    /// `"helm"` dedup case in `rows::ensure_rows_cache`.
    pub(super) fn open_helm_releases(&mut self) {
        let Some(secrets) = self.cluster.resolve("secrets") else {
            self.flash_warn("secrets kind unavailable");
            return;
        };
        self.stack.clear();
        self.workloads = None;
        self.kind = Some(secrets);
        self.kind_plural = "helm".into();
        self.labels = Some("owner=helm".into());
        self.fields = Some("type=helm.sh/release.v1".into());
        self.owner = None;
        self.scope_label = None;
        self.filter.clear();
        self.reset_sort();
        self.table_state.select(Some(0));
        self.flash = "Viewing Helm releases".into();
        self.flash_err = false;
        // Deliberately not recorded in the `[`/`]` root-view history: that
        // history replays entries via `cluster.resolve(kind_plural)` +
        // `set_root_view`, neither of which know about the synthetic "helm"
        // plural (resolve would fail, and set_root_view would reset it back
        // to "secrets" even if it didn't) — recording it would produce a
        // history entry that can't be replayed correctly.
        self.start_watch();
    }

    pub fn namespace_label(&self) -> String {
        if self.namespace.is_empty() {
            "all namespaces".to_string()
        } else if let Some(names) = self.namespace_patterns.get(&self.namespace) {
            let incomplete = if self.namespace_errors.is_empty() {
                ""
            } else {
                ", incomplete"
            };
            format!(
                "{} ({} namespaces{incomplete})",
                self.namespace,
                names.len()
            )
        } else if self.namespace_is_pattern() {
            format!("{} (unresolved)", self.namespace)
        } else {
            self.namespace.clone()
        }
    }

    /// Display name for synthetic views (Helm releases/history), which are
    /// backed by a real kind (`secrets`) that has nothing to do with what's
    /// on screen. `None` for ordinary kind-backed views.
    fn synthetic_title(&self) -> Option<&'static str> {
        match self.kind_plural.as_str() {
            "helm" => Some("helm"),
            "helmhistory" => Some("helm history"),
            crate::rollout::VIEW => Some("rollout history"),
            _ => None,
        }
    }

    /// The "Resource:" label shown in the header. Usually just `self.kind`'s
    /// title, but naming synthetic views after `kind_plural` instead keeps
    /// the header honest about what's actually being browsed.
    pub fn resource_title(&self) -> String {
        match self.synthetic_title() {
            Some(t) => t.to_string(),
            None => self
                .kind
                .as_ref()
                .map(|k| k.title())
                .unwrap_or_else(|| "—".into()),
        }
    }

    /// The list panel's border title (k9s-style bare plural), with the same
    /// synthetic-view exception as `resource_title` so the Helm views don't
    /// leak their backing `secrets` kind.
    pub fn list_title(&self) -> String {
        match self.synthetic_title() {
            Some(t) => t.to_string(),
            None => self
                .kind
                .as_ref()
                .map(|k| k.ar.plural.clone())
                .unwrap_or_else(|| "resources".into()),
        }
    }

    // ----- view history (`[` / `]`) ---------------------------------------

    pub(super) fn save_history_filter(&mut self) {
        let view = self.view_plural().to_string();
        let layout = self.active_layout().map(str::to_string);
        if self.stack.is_empty()
            && let Some(entry) = self.history.get_mut(self.history_pos)
            && entry.kind_plural == view
            && entry.namespace == self.namespace
        {
            entry.filter = self.filter.clone();
            entry.layout = layout;
        }
    }

    /// Record the current root view (kind + namespace). Called after every
    /// root switch; navigating with `[`/`]` bypasses this so hopping through
    /// history doesn't rewrite it. A new entry truncates the forward tail.
    pub(super) fn record_history(&mut self) {
        let Some(kind) = self.kind.as_ref() else {
            return;
        };
        let entry = ViewEntry {
            kind_plural: self.kind_plural.clone(),
            kind_group: kind.ar.group.clone(),
            kind_version: kind.ar.version.clone(),
            kind_name: kind.ar.kind.clone(),
            synthetic_api_resources: self.api_resources_active(),
            namespace: self.namespace.clone(),
            filter: self.filter.clone(),
            layout: self.active_layout().map(str::to_string),
        };
        if self.history.get(self.history_pos) == Some(&entry) {
            return;
        }
        self.history.truncate(self.history_pos + 1);
        self.history.push(entry);
        if self.history.len() > HISTORY_MAX {
            self.history.remove(0);
        }
        self.history_pos = self.history.len() - 1;
    }

    pub(super) fn history_back(&mut self) {
        if self.history_pos == 0 {
            self.flash_warn("already at oldest view");
            return;
        }
        self.save_history_filter();
        self.history_pos -= 1;
        self.apply_history_entry();
    }

    pub(super) fn history_forward(&mut self) {
        if self.history_pos + 1 >= self.history.len() {
            self.flash_warn("already at newest view");
            return;
        }
        self.save_history_filter();
        self.history_pos += 1;
        self.apply_history_entry();
    }

    fn apply_history_entry(&mut self) {
        let Some(entry) = self.history.get(self.history_pos).cloned() else {
            return;
        };
        if entry.kind_plural == workloads::VIEW && self.cluster.resolve(workloads::VIEW).is_none() {
            self.namespace = entry.namespace;
            self.set_workloads_root(workloads::WorkloadsView::default());
            self.filter = entry.filter;
            self.flash = format!(
                "history {}/{}: workloads in {}",
                self.history_pos + 1,
                self.history.len(),
                self.namespace_label()
            );
            self.flash_err = false;
            self.start_watch();
            return;
        }
        if entry.kind_plural == ns_resources::VIEW
            && self.cluster.resolve(ns_resources::VIEW).is_none()
        {
            self.namespace = entry.namespace;
            self.set_ns_resources_root();
            self.filter = entry.filter;
            self.flash = format!(
                "history {}/{}: resources in {}",
                self.history_pos + 1,
                self.history.len(),
                self.namespace_label()
            );
            self.flash_err = false;
            self.start_watch();
            return;
        }
        if entry.synthetic_api_resources {
            self.namespace = entry.namespace;
            self.set_api_resources_root();
            self.filter = entry.filter;
            self.start_watch();
            self.flash = format!(
                "history {}/{}: api-resources",
                self.history_pos + 1,
                self.history.len()
            );
            self.flash_err = false;
            return;
        }
        let resolved = self
            .cluster
            .discovered_resources()
            .iter()
            .find(|r| {
                r.kind.ar.group == entry.kind_group
                    && r.kind.ar.version == entry.kind_version
                    && r.kind.ar.plural.eq_ignore_ascii_case(&entry.kind_plural)
                    && r.kind.ar.kind == entry.kind_name
            })
            .map(|r| r.kind.clone())
            .or_else(|| {
                if entry.kind_group.is_empty() {
                    self.cluster.resolve(&entry.kind_plural)
                } else {
                    let qualified = format!("{}.{}", entry.kind_plural, entry.kind_group);
                    self.cluster
                        .resolve(&qualified)
                        .or_else(|| self.cluster.resolve(&entry.kind_plural))
                }
            });
        let Some(kind) = resolved else {
            self.flash_warn(&format!("cannot resolve '{}' anymore", entry.kind_plural));
            return;
        };
        self.namespace = entry.namespace;
        let title = kind.title();
        self.set_root_view(kind);
        let layout_warning = self
            .select_layout(entry.layout.as_deref().unwrap_or("default"))
            .err();
        if layout_warning.is_some() {
            let _ = self.select_layout("default");
        }
        self.filter = entry.filter;
        self.flash = format!(
            "history {}/{}: {title} in {}",
            self.history_pos + 1,
            self.history.len(),
            self.namespace_label()
        );
        self.flash_err = false;
        self.start_watch();
        if let Some(warning) = layout_warning {
            self.flash_warn(&warning);
        }
    }

    pub(super) fn push_frame(&mut self) {
        self.save_history_filter();
        if self.kind.is_none() {
            return;
        }
        self.restore_workloads_identity();
        self.stack.push(Frame {
            kind: self.kind.clone(),
            kind_plural: self.kind_plural.clone(),
            namespace: self.namespace.clone(),
            labels: self.labels.clone(),
            fields: self.fields.clone(),
            owner: self.owner.clone(),
            rollout_managed: self.rollout_managed.clone(),
            filter: self.filter.clone(),
            scope_label: self.scope_label.clone(),
            selected: self.table_state.selected(),
            workloads: self.workloads.take(),
        });
    }

    pub(super) fn restore(&mut self, f: Frame) {
        self.kind = f.kind;
        self.kind_plural = f.kind_plural;
        self.namespace = f.namespace;
        self.labels = f.labels;
        self.fields = f.fields;
        self.owner = f.owner;
        self.rollout_managed = f.rollout_managed;
        self.filter = f.filter;
        self.scope_label = f.scope_label;
        self.workloads = f.workloads;
        self.reset_sort();
        self.table_state.select(f.selected.or(Some(0)));
    }

    pub(super) fn pop_frame(&mut self) -> bool {
        if let Some(f) = self.stack.pop() {
            self.restore(f);
            self.start_watch();
            true
        } else {
            false
        }
    }

    /// Fold one watched object into the store. `partition` names the watch
    /// it came from when the view runs several.
    pub(super) fn apply_watched(
        &mut self,
        partition: Option<&str>,
        key: String,
        obj: DynamicObject,
    ) {
        // Record state changes against the previous version before it's
        // overwritten (session-local timeline), and keep that version
        // for the session diff (`:diff` on objects with no
        // last-applied annotation).
        let prev = self.store.latest_in(partition, &key);
        let kind = self.watched_plural(&key).to_string();
        self.timeline
            .observe_as(&self.kind_plural, &kind, &key, prev.map(Arc::as_ref), &obj);
        if let Some(prev) = prev
            && prev.metadata.resource_version != obj.metadata.resource_version
        {
            // An `Arc` bump, not a deep copy of the object's whole
            // JSON body — this runs on every changed watch event.
            self.prev_revisions
                .insert(&self.kind_plural, &key, Arc::clone(prev));
        }
        match self.store.apply_in(partition, key.clone(), obj) {
            StoreMutation::Inserted => self.invalidate_row(&key),
            StoreMutation::Updated => self.invalidate_row_contents(&key),
            StoreMutation::Buffered | StoreMutation::Removed | StoreMutation::Unchanged => {}
        }
    }

    fn delete_watched(&mut self, partition: Option<&str>, key: &str) {
        let kind = self.watched_plural(key).to_string();
        self.timeline
            .observe_delete_as(&self.kind_plural, &kind, key);
        if let Some(obj) = self.store.latest_in(partition, key) {
            self.server_table.remove(key, obj.metadata.uid.as_deref());
        }
        if self.store.remove_in(partition, key) == StoreMutation::Removed {
            self.invalidate_row(key);
        }
    }

    /// (Re)start the watch for the current kind/namespace/selectors. `-l`/
    /// `-f` selectors from the filter are merged with any drill-down
    /// selectors and sent to the API, so those filter terms are evaluated
    /// server-side; the generation bump drops the superseded stream.
    pub fn start_watch(&mut self) {
        if self.namespace_is_pattern() && !self.namespace_patterns.contains_key(&self.namespace) {
            self.bump_generation();
            self.resolve_namespace_pattern(self.namespace.clone(), NamespacePatternAction::Resume);
            return;
        }
        self.namespace_request += 1;
        self.namespace_errors.clear();
        self.restore_workloads_identity();
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let (filter_labels, filter_fields) = {
            let parsed = self.parsed_filter();
            (
                parsed.labels().map(str::to_string),
                parsed.fields().map(str::to_string),
            )
        };
        // This watch replaces any pending context connection. Its result
        // becomes stale when the generation changes below.
        if self.context_switch_target.take().is_some() {
            self.pending_resource_query = None;
            self.pending_bookmark = None;
            self.pending_workspace = None;
            self.pending_argocd_target = None;
            self.pending_argocd_return = None;
        }
        self.applied_filter_labels = filter_labels;
        self.applied_filter_fields = filter_fields;
        self.clear_watch_error_flash();
        self.clear_progress_flash();
        self.stop_plugins();
        self.cancel_adjacent_request();
        self.cancel_rbac();
        self.reset_preview();
        self.generation += 1;
        self.watch_polling = false;
        self.container_history = metrics_history::ContainerHistory::default();
        self.gen_flag.store(self.generation, Ordering::SeqCst);
        for t in self.tasks.drain(..) {
            t.abort();
        }
        self.server_table = crate::server_table::State::default();
        self.server_table_started = false;
        // Stash the outgoing view's rows, then show the incoming view's
        // cached snapshot (if it was visited recently) so navigation renders
        // instantly — the fresh watch relists behind it and swaps in on sync.
        self.stash_view_snapshot();
        let watch_labels = join_selectors(&self.labels, &self.applied_filter_labels);
        let watch_fields = join_selectors(&self.fields, &self.applied_filter_fields);
        let key = ViewKey {
            resource: kind.resource_key(),
            kind_plural: self.kind_plural.clone(),
            namespace: self.namespace.clone(),
            namespaces: self.watch_namespaces(),
            labels: watch_labels.clone(),
            fields: watch_fields.clone(),
        };
        self.store.clear();
        if let Some(cached) = self.view_cache.get(&key) {
            self.store.seed(cached.clone());
        }
        if self.namespace_is_pattern() && kind.namespaced && self.workloads.is_none() {
            self.store.set_namespaces(&self.watch_namespaces());
        }
        self.watch_key = Some(key);
        self.metrics.clear();
        self.container_metrics.clear();
        self.node_loads = None;
        self.clear_marks();
        self.range_selection = None;
        self.clear_rows_cache();
        if self.table_state.selected().is_none() {
            self.table_state.select(Some(0));
        }
        self.refresh_view_spec();
        // The remembered per-kind sort wins over a view's configured initial
        // sort: the memory *is* the user's last explicit choice for this kind.
        self.apply_remembered_sort();
        self.apply_view_sort();
        self.maybe_fetch_printer_columns(&kind);
        if self.workloads.is_some() {
            self.start_workload_watches(watch_labels, watch_fields);
        } else if self.ns_resources_active() {
            self.start_ns_resources();
        } else if self.api_resources_active() {
            self.start_api_resources();
        } else {
            self.start_namespace_watches(&kind, watch_labels, watch_fields);
        }

        if self.metrics_columns() {
            self.spawn_metrics_poll();
        }
        if self.node_capacity_columns() {
            self.spawn_node_pods_poll();
        }

        // Refresh RBAC allow-list when the namespace changes.
        if self.last_rbac_ns.as_deref() != Some(self.namespace.as_str()) {
            self.last_rbac_ns = Some(self.namespace.clone());
            self.rbac_allowed = None;
            self.refresh_rbac();
        }
        self.sync_preview();
    }

    /// Stash the current store contents in the view cache under the running
    /// watch's key, so navigating back to this view renders it instantly.
    /// Only a fully-synced set is kept — a partial initial list would read as
    /// "resources disappeared" when redisplayed later.
    pub(super) fn stash_view_snapshot(&mut self) {
        let Some(key) = self.watch_key.take() else {
            return;
        };
        if !self.store.synced || self.store.is_empty() {
            return;
        }
        self.view_cache_order.retain(|k| *k != key);
        self.view_cache_order.push_back(key.clone());
        self.view_cache.insert(key, self.store.take_items());
        self.evict_view_cache();
    }

    /// Drop least-recently-used snapshots until the cache is under both of its
    /// bounds.
    ///
    /// The view count alone is not a memory bound: eight snapshots of a
    /// 2,000-pod view cost ~143 MiB where one costs ~18 MiB (see
    /// `examples/memprobe.rs`), because the cap counts *views*, not objects.
    /// So a second bound caps the total retained objects. The most recent
    /// entry is always kept even if it alone exceeds the object bound —
    /// dropping it would defeat the one case the cache exists for, which is
    /// stepping straight back into the view you just left.
    fn evict_view_cache(&mut self) {
        let too_many_objects = |cache: &HashMap<ViewKey, crate::store::Items>| {
            cache.values().map(HashMap::len).sum::<usize>() > VIEW_CACHE_MAX_OBJECTS
        };
        while self.view_cache_order.len() > VIEW_CACHE_MAX
            || (self.view_cache_order.len() > 1 && too_many_objects(&self.view_cache))
        {
            match self.view_cache_order.pop_front() {
                Some(oldest) => {
                    self.view_cache.remove(&oldest);
                }
                None => break,
            }
        }
    }

    /// Drop every cached view snapshot (context switch: another cluster's
    /// resources, and possibly different RBAC, must never be redisplayed).
    pub(super) fn clear_view_cache(&mut self) {
        self.watch_key = None;
        self.namespace_patterns.clear();
        self.namespace_request += 1;
        self.view_cache.clear();
        self.view_cache_order.clear();
    }

    /// Read CRD columns first, then try server Tables if no columns are available.
    pub(super) fn maybe_fetch_printer_columns(&mut self, kind: &Kind) {
        if !self.uses_printer_columns(kind) {
            return;
        }
        if self.crd_views.contains_key(&kind.resource_key()) {
            self.maybe_start_server_table();
            return;
        }
        let Some(crd_kind) = self.cluster.resolve("customresourcedefinitions") else {
            self.crd_views.insert(kind.resource_key(), None);
            self.maybe_start_server_table();
            return;
        };
        let client = self.cluster.client.clone();
        let name = format!("{}.{}", self.kind_plural, kind.ar.group);
        let version = kind.ar.version.clone();
        let resource = kind.resource_key();
        let tx = self.tx.clone();
        let genr = self.generation;
        let handle = tokio::spawn(async move {
            let api: Api<DynamicObject> = Api::all_with(client, &crd_kind.ar);
            let view = tokio::time::timeout(Duration::from_secs(10), api.get(&name))
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|crd| crate::views::printer_columns_view(&crd.data, &version));
            let _ = tx
                .send(Msg::PrinterColumns {
                    generation: genr,
                    resource,
                    view: Box::new(view),
                })
                .await;
        });
        self.tasks.push(handle);
    }

    /// Whether `kind`'s columns come from its CRD printer columns, or the
    /// server Table when it has none: an uncurated custom resource whose
    /// active view declares no columns.
    fn uses_printer_columns(&self, kind: &Kind) -> bool {
        !kind.ar.group.is_empty()
            && kind.ar.plural.to_lowercase() == self.kind_plural
            && !crate::columns::has_curated(&kind.ar.group, &self.kind_plural)
            && self.active_user_view().is_none_or(|v| v.columns.is_empty())
    }

    /// The current kind's CRD printer-column lookup has not answered yet, so
    /// its columns are still the provisional NAME/AGE.
    pub(super) fn printer_columns_pending(&self) -> bool {
        self.kind.as_ref().is_some_and(|kind| {
            self.uses_printer_columns(kind) && !self.crd_views.contains_key(&kind.resource_key())
        })
    }

    pub(super) fn server_table_eligible(&self) -> bool {
        let Some(kind) = &self.kind else { return false };
        !self.namespace_is_pattern()
            && self.uses_printer_columns(kind)
            && self
                .crd_views
                .get(&kind.resource_key())
                .is_some_and(Option::is_none)
    }

    fn maybe_start_server_table(&mut self) {
        if self.server_table_started || !self.server_table_eligible() {
            return;
        }
        let Some(kind) = &self.kind else { return };
        self.server_table_started = true;
        self.tasks.push(self.cluster.spawn_server_table(
            kind,
            &self.namespace,
            join_selectors(&self.labels, &self.applied_filter_labels),
            join_selectors(&self.fields, &self.applied_filter_fields),
            self.generation,
            self.tx.clone(),
        ));
    }

    /// Restart the watch when the filter's `-l`/`-f` selectors no longer
    /// match what it was started with — applying them server-side, or
    /// dropping them once cleared. No-op otherwise, so local-only filter
    /// edits never cost a rewatch.
    pub(super) fn sync_filter_selectors(&mut self) {
        if !self.filter_selectors_pending() {
            return;
        }
        self.start_watch();
        if self.filter_server_side() {
            let mut parts = Vec::new();
            if let Some(l) = &self.applied_filter_labels {
                parts.push(format!("-l {l}"));
            }
            if let Some(f) = &self.applied_filter_fields {
                parts.push(format!("-f {f}"));
            }
            self.flash = format!("server-side filter: {}", parts.join(" "));
        } else {
            self.flash = "server-side filter cleared".into();
        }
        self.flash_err = false;
    }

    /// Query SelfSubjectRulesReview for the active namespace to learn which
    /// resources the user can list, so the palette can hide the rest.
    pub(super) fn refresh_rbac(&self) {
        if self.namespace_is_pattern() {
            return;
        }
        use k8s_openapi::api::authorization::v1::{
            SelfSubjectRulesReview, SelfSubjectRulesReviewSpec,
        };
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        // Namespace this review is computed for (echoed back so a stale result
        // from a previous namespace/context is dropped). SelfSubjectRulesReview
        // needs a concrete namespace, so "" falls back to "default".
        let current_ns = self.namespace.clone();
        let review_ns = if current_ns.is_empty() {
            "default".to_string()
        } else {
            current_ns.clone()
        };
        tokio::spawn(async move {
            let review = SelfSubjectRulesReview {
                spec: SelfSubjectRulesReviewSpec {
                    namespace: Some(review_ns),
                },
                ..Default::default()
            };
            let api: Api<SelfSubjectRulesReview> = Api::all(client);
            let Ok(resp) = api.create(&kube::api::PostParams::default(), &review).await else {
                return; // can't review → leave palette unfiltered
            };
            let Some(status) = resp.status else { return };
            // On clusters that delegate authorization (e.g. GKE → Google IAM),
            // the review comes back `incomplete` and can't enumerate what we can
            // actually access. Filtering on a partial list would wrongly hide
            // everything, so leave the palette unfiltered in that case.
            if status.incomplete {
                return;
            }
            let mut allowed = HashSet::new();
            for rule in status.resource_rules {
                let can_list = rule.verbs.iter().any(|v| v == "list" || v == "*");
                if !can_list {
                    continue;
                }
                for res in rule.resources.unwrap_or_default() {
                    if res == "*" {
                        allowed.insert("*".to_string());
                    } else {
                        // strip subresources like "pods/log"
                        allowed.insert(res.split('/').next().unwrap_or(&res).to_string());
                    }
                }
            }
            // Parsed nothing usable → don't hide the whole palette.
            if allowed.is_empty() {
                return;
            }
            let _ = tx
                .send(Msg::Rbac {
                    generation: genr,
                    ns: current_ns,
                    allowed,
                })
                .await;
        });
    }

    /// Whether a resource plural is visible under the current RBAC allow-list.
    pub(super) fn rbac_visible(&self, plural: &str) -> bool {
        match &self.rbac_allowed {
            None => true,
            Some(set) => set.contains("*") || set.contains(plural),
        }
    }

    /// Poll the metrics API every few seconds for the current pods/nodes view.
    pub(super) fn spawn_metrics_poll(&mut self) {
        let base = self.kind_plural.clone();
        let Some(mkind) = self.cluster.resolve(&format!("{base}.metrics.k8s.io")) else {
            return; // metrics-server not installed
        };
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let flag = self.gen_flag.clone();
        let namespaces = if mkind.namespaced {
            self.watch_namespaces()
        } else {
            vec![String::new()]
        };
        let ar = mkind.ar.clone();
        let namespaced = mkind.namespaced;
        let is_node = base == "nodes";

        let handle = tokio::spawn(async move {
            loop {
                if flag.load(Ordering::SeqCst) != genr {
                    break;
                }
                let mut items = Vec::new();
                let mut failure = None;
                let mut succeeded = false;
                for ns in &namespaces {
                    let api = crate::k8s::dynamic_api(client.clone(), &ar, namespaced, ns);
                    match api.list(&ListParams::default()).await {
                        Ok(list) => {
                            succeeded = true;
                            items.extend(list.items);
                        }
                        Err(error) => {
                            failure = Some(format!("{ns}: {error}"));
                        }
                    }
                }
                let msg = {
                    let mut data = HashMap::new();
                    let mut containers = HashMap::new();
                    for item in items {
                        let name = item.metadata.name.clone().unwrap_or_default();
                        let key = match &item.metadata.namespace {
                            Some(n) => format!("{n}/{name}"),
                            None => name,
                        };
                        if !is_node {
                            for (container, usage) in container_usage_of(&item) {
                                containers.insert(format!("{key}/{container}"), usage);
                            }
                        }
                        data.insert(key, usage_of(&item, is_node));
                    }
                    Msg::Metrics {
                        generation: genr,
                        data,
                        containers,
                    }
                };
                if succeeded && tx.send(msg).await.is_err() {
                    break;
                }
                if let Some(error) = failure {
                    let _ = tx
                        .send(Msg::MetricsError {
                            generation: genr,
                            error,
                        })
                        .await;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        self.tasks.push(handle);
    }

    /// Watch the pods API for the nodes view: pod count and committed
    /// requests and limits per node. Counts non-terminated pods — Succeeded/Failed pods hold no
    /// node resources — mirroring `kubectl describe node`. Replaces a full
    /// cluster-wide pod re-list every 10s with one watch, kept incrementally
    /// up to date and coalesced to at most one `Msg::NodePods` per second.
    ///
    /// RBAC granting `list` but not `watch` still works: a refused watch falls
    /// back to the old 10-second list poll. Other transient watcher failures
    /// use client-go's backoff while the stream heals itself.
    pub(super) fn spawn_node_pods_poll(&mut self) {
        let Some(pkind) = self.cluster.resolve("pods") else {
            return;
        };
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let flag = self.gen_flag.clone();
        let ar = pkind.ar.clone();

        let handle = tokio::spawn(async move {
            let api: Api<DynamicObject> = Api::all_with(client, &ar);
            let cfg = watcher::Config::default()
                .any_semantic()
                .fields("status.phase!=Succeeded,status.phase!=Failed");
            // `watcher` re-lists as fast as the stream is polled, so an error
            // that does not clear itself would hammer the API server —
            // measured at ~9,800 requests a second against a test server.
            //
            // The pacing is driven here rather than through `.default_backoff()`
            // because that wrapper resets on *any* `Ok` item, and `watcher`
            // emits `Ok(Event::Init)` before every list attempt. A failing
            // initial list therefore cycles `Init -> error -> minimum delay`
            // forever and never escalates, which is worse than the 10s list
            // poll it replaced. The strategy is still client-go's — 800ms
            // doubling to 30s, jittered, self-resetting after 2 minutes of
            // quiet — but it is reset only once the stream has actually got
            // somewhere: see `established` below.
            let mut stream = watcher(api.clone(), cfg).boxed();
            let mut backoff = watcher::DefaultBackoff::default();
            // Kept incrementally so per-node totals never need a full rescan
            // of the cluster's pods.
            let mut loads = crate::columns::NodeLoads::default();
            let mut dirty = false;
            // The initial list arrives as a stream of `InitApply`s, so the
            // counts are incomplete until `InitDone`. Publishing mid-init
            // would walk the PODS column up from zero on every (re)sync —
            // the old full-list poll only ever emitted complete counts.
            let mut synced = false;
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut poll_fallback = false;
            loop {
                tokio::select! {
                    maybe_event = stream.next() => {
                        let Some(event) = maybe_event else { break };
                        if flag.load(Ordering::SeqCst) != genr {
                            break;
                        }
                        // Progress, as opposed to another doomed list attempt.
                        // `Init` and the `InitApply`s behind it are replayed on
                        // every attempt, so resetting on those is exactly the
                        // mistake `.default_backoff()` makes.
                        let established = matches!(
                            event,
                            Ok(watcher::Event::Apply(_)
                                | watcher::Event::Delete(_)
                                | watcher::Event::InitDone)
                        );
                        if established {
                            backoff.reset();
                        }
                        match event {
                            Ok(watcher::Event::Apply(obj)) | Ok(watcher::Event::InitApply(obj)) => {
                                dirty |= loads.apply(row_key(&obj), &obj);
                            }
                            Ok(watcher::Event::Delete(obj)) => {
                                dirty |= loads.remove(&row_key(&obj));
                            }
                            Ok(watcher::Event::Init) => {
                                loads.clear();
                                synced = false;
                            }
                            Ok(watcher::Event::InitDone) => {
                                synced = true;
                                dirty = true;
                            }
                            // A list-only RBAC grant cannot maintain counts via
                            // this watcher: after a refused watch, kube retries
                            // that watch from the same resourceVersion rather
                            // than re-listing. Restore the periodic list path in
                            // that case.
                            Err(error) if node_pods_watch_forbidden(&error) => {
                                poll_fallback = true;
                                break;
                            }
                            // Everything else is transient and the stream heals
                            // itself, so pace the next attempt and stay on the
                            // watch. Sleeping here also stops publishing while
                            // the counts are going nowhere; `dirty` survives, so
                            // the next tick after recovery still emits.
                            Err(_) => {
                                let delay =
                                    backoff.next().unwrap_or(NODE_PODS_BACKOFF_CEILING);
                                tokio::time::sleep(delay).await;
                            }
                        }
                    }
                    _ = ticker.tick() => {
                        if flag.load(Ordering::SeqCst) != genr {
                            break;
                        }
                        if dirty && synced {
                            if tx
                                .send(Msg::NodePods {
                                    generation: genr,
                                    loads: loads.snapshot(),
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                            dirty = false;
                        }
                    }
                }
            }

            if !poll_fallback {
                return;
            }

            let params =
                ListParams::default().fields("status.phase!=Succeeded,status.phase!=Failed");
            loop {
                if flag.load(Ordering::SeqCst) != genr {
                    break;
                }
                if let Ok(list) = api.list(&params).await {
                    let mut loads = crate::columns::NodeLoads::default();
                    for item in list {
                        loads.apply(row_key(&item), &item);
                    }
                    if tx
                        .send(Msg::NodePods {
                            generation: genr,
                            loads: loads.snapshot(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });
        self.tasks.push(handle);
    }

    fn set_watch_error_flash(&mut self, error: String, failure: WatchFailure) {
        let error = self.credential_error_for(&error, failure).unwrap_or(error);
        self.borrow_status(format!("watch failed; retrying: {error}"), true);
        self.watch_error_flash = Some(self.flash.clone());
    }

    /// Drop what a failed context switch was going to open.
    pub(super) fn abandon_switch_destination(&mut self) {
        self.pending_resource_query = None;
        self.pending_bookmark = None;
        self.pending_workspace = None;
        // A jump that never landed reopens the view it left; a
        // return that never landed leaves its way back on the table.
        if let Some(jump) = self.pending_argocd_target.take() {
            self.reopen_argocd(jump.back);
        }
        if let Some(back) = self.pending_argocd_return.take() {
            self.argocd_return = Some(back);
        }
    }

    fn show_watch_error(&mut self, error: String, failure: WatchFailure) {
        self.watch_errors = self.watch_errors.saturating_add(1);
        self.last_error = Some(error.clone());
        crate::log_warn!("view.error", kind = self.kind_plural, error = error);
        self.note_watch_failure(failure);
        self.set_watch_error_flash(error, failure);
        if failure == WatchFailure::NeedsInput {
            self.offer_authentication(self.cluster.context.clone(), false);
        }
    }

    fn clear_watch_error_flash(&mut self) -> bool {
        if self.watch_error_flash.take().as_ref() == Some(&self.flash) {
            self.borrow_status(String::new(), false);
            true
        } else {
            false
        }
    }

    pub(super) fn bump_generation(&mut self) {
        self.clear_watch_error_flash();
        self.stop_resource_refresh();
        self.clear_document_source();
        self.cancel_explain_request();
        self.explain_refresh_source = None;
        self.stop_event_stream();
        self.clear_progress_flash();
        self.stop_plugins();
        self.cancel_adjacent_request();
        self.cancel_rbac();
        self.reset_preview();
        self.generation += 1;
        self.watch_polling = false;
        self.container_history = metrics_history::ContainerHistory::default();
        self.gen_flag.store(self.generation, Ordering::SeqCst);
        for t in self.tasks.drain(..) {
            t.abort();
        }
        self.server_table = crate::server_table::State::default();
        self.server_table_started = false;
    }

    /// Fold one background message into the app, then tidy up after any view
    /// it displaced. The key path has the same sweep in `handle_key`; a
    /// message that opens a document view (a finished describe, a plugin
    /// report, a bundle) can displace the PVC browser without a keystroke
    /// being involved at all.
    pub fn handle_msg(&mut self, msg: Msg) {
        let faults_active = self.faults_filter_active();
        let saved = self.faults_selection();
        if matches!(self.handle_msg_unrestored(msg), MessageSelection::Restore) && faults_active {
            self.restore_faults_selection(saved);
        }
        self.sync_preview();
    }

    /// Apply a batch of messages and restore the faults filter selection once.
    pub fn handle_msgs(&mut self, msgs: impl IntoIterator<Item = Msg>) {
        let faults_active = self.faults_filter_active();
        let mut saved = self.faults_selection();
        let generation = self.generation;
        let mut restore = false;
        for msg in msgs {
            match self.handle_msg_unrestored(msg) {
                MessageSelection::Restore => restore = true,
                MessageSelection::FilterReselected => {
                    // Later messages must preserve the completed selection.
                    saved = self.faults_selection();
                    restore = false;
                }
                MessageSelection::Unchanged => {}
            }
        }
        if restore && faults_active && generation == self.generation {
            self.restore_faults_selection(saved);
        }
        self.sync_preview();
    }

    fn handle_msg_unrestored(&mut self, msg: Msg) -> MessageSelection {
        let matches_container_pod = |key: &str| {
            self.container_pod.as_ref().is_some_and(|(ns, pod)| {
                key == format!("{ns}/{pod}") || key == format!("pods/{ns}/{pod}")
            })
        };
        let refresh_containers = match &msg {
            Msg::Applied {
                generation, key, ..
            }
            | Msg::Deleted { generation, key } => {
                *generation == self.generation && matches_container_pod(key)
            }
            Msg::Reset { generation } | Msg::Synced { generation } => {
                *generation == self.generation
            }
            Msg::NamespaceWatch {
                generation, event, ..
            } if *generation == self.generation => match event.as_ref() {
                Msg::Applied { key, .. } | Msg::Deleted { key, .. } => matches_container_pod(key),
                Msg::Reset { .. } | Msg::Synced { .. } => true,
                _ => false,
            },
            _ => false,
        };
        let selection = self.handle_msg_inner(msg);
        if refresh_containers {
            self.sync_container_picker();
        }
        self.check_resource_refresh();
        self.reconcile_overlays();
        selection
    }

    fn faults_selection(&self) -> Option<(String, Option<String>)> {
        if self.faults_filter_active() {
            self.selected_ref()
                .map(|o| (self.key_of(o), o.metadata.uid.clone()))
        } else {
            None
        }
    }

    fn restore_faults_selection(&mut self, saved: Option<(String, Option<String>)>) {
        let index = saved.and_then(|(key, uid)| {
            if self.store.get(&key)?.metadata.uid != uid {
                return None;
            }
            self.row_index(&key)
        });
        self.table_state.select(index);
    }

    fn handle_msg_inner(&mut self, msg: Msg) -> MessageSelection {
        let preserve_selection = match &msg {
            Msg::Applied { generation, .. }
            | Msg::Deleted { generation, .. }
            | Msg::Reset { generation }
            | Msg::Synced { generation } => *generation == self.generation,
            Msg::NamespaceWatch {
                generation, event, ..
            } if *generation == self.generation => matches!(
                event.as_ref(),
                Msg::Applied { .. } | Msg::Deleted { .. } | Msg::Reset { .. } | Msg::Synced { .. }
            ),
            _ => false,
        };
        match msg {
            Msg::NamespacePattern {
                generation,
                request,
                pattern,
                action,
                result,
            } if generation == self.generation && request == self.namespace_request => {
                self.finish_namespace_pattern(pattern, action, result);
            }
            Msg::NamespaceWatch {
                generation,
                namespace,
                event,
            } if generation == self.generation => match *event {
                Msg::Reset { .. } => {
                    if self.store.namespace_synced(&namespace) {
                        self.watch_reconnects = self.watch_reconnects.saturating_add(1);
                    }
                    self.store.begin_namespace_reset(&namespace);
                }
                Msg::Synced { .. } => {
                    self.store.finish_namespace_sync(&namespace);
                    self.clear_rows_cache();
                }
                Msg::WatchError { error, failure, .. } => {
                    self.namespace_errors
                        .insert(namespace.clone(), (error.clone(), failure));
                    self.show_watch_error(
                        format!("{namespace}: {error}; results incomplete"),
                        failure,
                    );
                }
                event @ (Msg::WatchRecovered { .. } | Msg::WatchPolling { .. }) => {
                    self.watch_polling |= matches!(event, Msg::WatchPolling { .. });
                    self.namespace_errors.remove(&namespace);
                    // Credentials that work for every namespace again are fine.
                    if self.namespace_errors.is_empty() {
                        self.note_watch_recovered();
                    }
                    if self.clear_watch_error_flash()
                        && let Some((namespace, (error, failure))) = self
                            .namespace_errors
                            .iter()
                            .min_by_key(|(namespace, _)| *namespace)
                    {
                        let failure = *failure;
                        self.set_watch_error_flash(
                            format!("{namespace}: {error}; results incomplete"),
                            failure,
                        );
                    }
                }
                Msg::Applied { key, obj, .. } => {
                    self.apply_watched(Some(&namespace), key, *obj);
                }
                Msg::Deleted { key, .. } => self.delete_watched(Some(&namespace), &key),
                event => self.handle_msg(event),
            },
            Msg::Reset { generation } if generation == self.generation => {
                // A reset after the view already synced is the watcher healing
                // a desync by re-listing — the one place a reconnect is
                // observable from here.
                if self.store.synced {
                    self.watch_reconnects = self.watch_reconnects.saturating_add(1);
                }
                // With rows on screen (cached snapshot or established watch)
                // the store buffers the relist and keeps showing them; only a
                // genuine clear invalidates what's rendered.
                if self.store.begin_reset() {
                    self.clear_rows_cache();
                }
            }
            Msg::Applied {
                generation,
                key,
                obj,
            } if generation == self.generation => self.apply_watched(None, key, *obj),
            Msg::NsResources {
                generation,
                claim,
                update,
            } if generation == self.generation => self.receive_ns_resources(claim, update),
            Msg::ApiResourcesRefreshed {
                epoch,
                generation,
                request,
                claim,
                result,
            } if epoch == self.context_epoch && request == self.api_resources_request => {
                self.receive_api_resources_refresh(generation, claim, result);
            }
            Msg::Deleted { generation, key } if generation == self.generation => {
                self.delete_watched(None, &key);
            }
            Msg::Synced { generation } if generation == self.generation => {
                if self.store.finish_sync() {
                    self.clear_rows_cache();
                }
            }
            Msg::WatchError {
                generation,
                error,
                failure,
            } if generation == self.generation => {
                self.show_watch_error(error, failure);
            }
            Msg::WatchRecovered { generation } if generation == self.generation => {
                self.note_watch_recovered();
                self.clear_watch_error_flash();
            }
            Msg::WatchPolling { generation } if generation == self.generation => {
                self.watch_polling = true;
                self.note_watch_recovered();
                self.clear_watch_error_flash();
            }
            Msg::Error { generation, error } if generation == self.generation => {
                self.watch_errors = self.watch_errors.saturating_add(1);
                self.last_error = Some(error.clone());
                crate::log_warn!("view.error", kind = self.kind_plural, error = error);
                self.borrow_status(format!("error: {error}"), true);
            }
            Msg::StateWriteFailed { id, error } => {
                self.last_state_write_error = Some(error.clone());
                crate::log_error!("state.write.failed", error = error);
                self.borrow_status(format!("state not saved: {error}"), true);
                if let Some(writer) = &self.state_writer {
                    writer.acknowledge_failure(id);
                }
            }
            Msg::Drain {
                claim,
                message,
                done,
                err,
            } => {
                if self.drain.claim == Some(claim) {
                    self.drain.message = message.clone();
                    self.drain.done = done;
                    self.drain.err = err;
                    if done {
                        self.drain.cancel = None;
                        self.set_claimed_status(claim, message, err);
                    }
                }
            }
            Msg::Flash {
                generation,
                claim,
                message,
                err,
            } if generation == self.generation => {
                self.set_claimed_status(claim, message, err);
                if self.argocd_refresh_claims.remove(&claim) && !err && self.argocd_view_active() {
                    self.refresh_argocd_quiet();
                }
            }
            Msg::Flash {
                message, err: true, ..
            } => self.report_stale_failure(message),
            Msg::UpdateCheck { claim, result } => self.finish_update_check(claim, result),
            Msg::Panic(error) => {
                crate::log_error!("task.panic", error = error);
                self.last_error = Some(error.clone());
                self.borrow_status(format!("internal error: {error}"), true);
            }
            Msg::Notify { epoch, id, text }
                if epoch == self.notify_epoch && self.notify_tasks.contains_key(&id) =>
            {
                let text = match self.notify_notes.get(&id) {
                    Some(note) => format!("{note} - {text}"),
                    None => text,
                };
                self.borrow_status(format!("🔔 {text}"), false);
                // Delivery happens once per frame in the run loop (see
                // `take_notification`), so a batch of these coalesces.
                self.pending_notify.push(text);
            }
            Msg::LogLines { generation, lines } if generation == self.log_gen => {
                self.push_log_lines(lines);
            }
            Msg::LogProviderDiscovered {
                generation,
                provider,
            } if generation == self.generation => {
                // Cache the resolution (discovered transport and/or detected
                // field names) for later `L` presses. A fully-configured
                // provider stays authoritative and is never replaced.
                if self
                    .log_provider
                    .as_ref()
                    .is_none_or(|p| p.needs_discovery() || p.needs_field_detection())
                {
                    let kind = provider.kind_label();
                    let lookback = provider.lookback_label.clone();
                    self.log_provider = Some(*provider);
                    if self.provider_logs_active() {
                        self.retitle_provider_logs(kind, &lookback);
                    }
                }
            }
            Msg::Metrics {
                generation,
                data,
                containers,
            } if generation == self.generation => {
                let sort_uses_metrics = self
                    .sort_column
                    .and_then(|i| {
                        let headers = self.display_headers();
                        headers.get(i).cloned()
                    })
                    .is_some_and(|h| self.spec.metric(&h).is_some());
                if !data.is_empty() || !containers.is_empty() {
                    self.metrics_seen = true;
                }
                self.metrics_error = None;
                self.metrics = data;
                self.container_metrics = containers;
                self.record_container_history(false);
                self.record_node_history();
                if sort_uses_metrics
                    || self
                        .parsed_filter()
                        .uses_metrics(&|key| self.spec.metric(key).is_some())
                {
                    self.invalidate_rows();
                }
            }
            Msg::NodePods { generation, loads } if generation == self.generation => {
                let sort_uses_load = self
                    .sort_column
                    .and_then(|i| self.display_headers().get(i).cloned())
                    .is_some_and(|h| self.spec.metric(&h).is_some_and(|m| m.node_load()));
                self.node_loads = Some(loads);
                if sort_uses_load
                    || self
                        .parsed_filter()
                        .uses_metrics(&|key| self.spec.metric(key).is_some_and(|m| m.node_load()))
                {
                    self.invalidate_rows();
                }
            }
            Msg::MetricsError { generation, error } if generation == self.generation => {
                self.metrics_error = Some(error);
                self.record_container_history(true);
            }
            Msg::PrinterColumns {
                generation,
                resource,
                view,
            } if generation == self.generation => {
                let for_current = self
                    .kind
                    .as_ref()
                    .is_some_and(|kind| kind.resource_key() == resource)
                    && resource.resource == self.kind_plural;
                self.crd_views.insert(resource, *view);
                if for_current {
                    self.refresh_view_spec();
                    // A remembered sort on a printer column only becomes
                    // resolvable now that the CRD's columns are known.
                    self.apply_remembered_sort();
                    self.apply_view_sort();
                    self.maybe_start_server_table();
                }
            }
            Msg::ServerTable {
                generation,
                resource,
                update,
            } if generation == self.generation
                && self.server_table_started
                && self.server_table_eligible()
                && self
                    .kind
                    .as_ref()
                    .is_some_and(|k| k.resource_key() == resource) =>
            {
                let (layout_changed, changed) = self.server_table.apply(update);
                if layout_changed {
                    self.refresh_view_spec();
                    self.apply_remembered_sort();
                    self.apply_view_sort();
                } else {
                    for key in changed {
                        self.invalidate_row_contents(&key);
                    }
                }
            }
            Msg::ServerTableError { generation, error }
                if generation == self.generation && self.server_table_eligible() =>
            {
                for key in self.server_table.clear_cells() {
                    self.invalidate_row_contents(&key);
                }
                crate::log_warn!("table.error", kind = self.kind_plural, error = error);
                self.last_error = Some(error.clone());
                self.borrow_status(error, true);
            }
            Msg::DirFile {
                generation,
                claim,
                request,
                title,
                result,
            } if generation == self.generation => {
                self.finish_dir_file(claim, request, title, result)
            }
            Msg::DirPlan {
                generation,
                claim,
                request,
                verb,
                path,
                result,
            } if generation == self.generation => {
                self.finish_dir_plan(claim, request, verb, path, *result)
            }
            Msg::FindResults {
                generation,
                claim,
                query,
                items,
                warn,
            } if generation == self.generation && Some(claim) == self.find_claim => {
                match warn {
                    Some(w) => {
                        self.set_claimed_status(claim, format!("find is incomplete — {w}"), true)
                    }
                    None => self.set_claimed_status(
                        claim,
                        format!("{} hit(s) for '{query}'", items.len()),
                        false,
                    ),
                }
                self.find_query = query;
                self.find_items = items;
                self.find_state
                    .select((!self.find_items.is_empty()).then_some(0));
            }
            Msg::PulseData {
                generation,
                claim,
                data,
            } if generation == self.generation => {
                self.set_recurring_status(
                    claim,
                    data.warn
                        .as_ref()
                        .map(|w| format!("pulse is incomplete — {w}")),
                );
                self.pulse = data;
            }
            Msg::RbacReport {
                generation,
                request,
                report,
            } => self.receive_rbac(generation, request, report),
            Msg::Rbac {
                generation,
                ns,
                allowed,
            } if generation == self.generation && ns == self.namespace => {
                self.rbac_allowed = Some(allowed);
            }
            Msg::XrayData {
                generation,
                claim,
                items,
                warn,
            } if generation == self.generation => {
                self.set_recurring_status(claim, warn.map(|w| format!("xray is incomplete — {w}")));
                let keep = self.xray_state.selected().unwrap_or(0);
                self.xray_items = items;
                self.xray_state
                    .select(Some(keep.min(self.xray_items.len().saturating_sub(1))));
            }
            Msg::Explain {
                epoch,
                generation,
                request,
                claim,
                title,
                source,
                findings,
                pods,
            } if epoch == self.context_epoch
                && generation == self.generation
                && request == self.explain_request =>
            {
                self.explain_claim = None;
                self.explain_pods = pods;
                self.explain_task = None;
                if let Some(source) = source {
                    if let Some(report) = self.explain_refresh_source.as_mut() {
                        report.object = *source.clone();
                    }
                    self.explain_source = Some(*source);
                }
                self.explain_selection_lost = false;
                self.explain_items = findings;
                self.explain_title = title;
                // Land the cursor on the first navigable finding, else the top.
                let first = self
                    .explain_items
                    .iter()
                    .position(|f| f.target.is_some())
                    .unwrap_or(0);
                self.explain_state
                    .select((!self.explain_items.is_empty()).then_some(first));
                // As in the `Msg::Gitops` arm below: the "explaining X…"
                // progress flash has done its job now the findings are up.
                self.clear_claimed_status(claim);
            }
            Msg::AdjacentSource {
                generation,
                request,
                claim,
                source,
            } if generation == self.generation && request == self.adjacent_request => {
                self.adjacent_source = Some(*source);
                self.gather_adjacent(request, claim);
            }
            Msg::Adjacent {
                generation,
                request,
                claim,
                title,
                items,
                warn,
            } if generation == self.generation && request == self.adjacent_request => {
                self.adjacent_claim = None;
                self.adjacent_warning = warn.clone();
                let count = items.len();
                self.adjacent_items = items;
                self.adjacent_title = title;
                self.adjacent_state.select((count > 0).then_some(0));
                match warn {
                    Some(w) => self.set_claimed_status(
                        claim,
                        format!("adjacent is incomplete — {w}"),
                        true,
                    ),
                    None => self.clear_claimed_status(claim),
                }
            }
            Msg::AdjacentChildren {
                generation,
                request,
                items,
                status,
                done,
            } if generation == self.generation && request == self.child_request => {
                self.adjacent_items.extend(items);
                crate::adjacent::dedup(&mut self.adjacent_items);
                if self.adjacent_state.selected().is_none() && !self.adjacent_items.is_empty() {
                    self.adjacent_state.select(Some(0));
                }
                self.child_status = status;
                if done {
                    self.child_task = None;
                }
            }
            Msg::Gitops {
                generation,
                request,
                claim,
                title,
                source,
                findings,
            } if generation == self.generation && request == self.gitops_request => {
                self.gitops_claim = None;
                if let Some(source) = source {
                    self.gitops_source = Some(*source);
                }
                self.gitops_items = findings;
                self.gitops_title = title;
                let first = self
                    .gitops_items
                    .iter()
                    .position(|f| f.target.is_some())
                    .unwrap_or(0);
                self.gitops_state
                    .select((!self.gitops_items.is_empty()).then_some(first));
                self.clear_claimed_status(claim);
            }
            Msg::Argocd {
                generation,
                request,
                report,
            } if generation == self.generation && request == self.argocd_request => {
                self.apply_argocd_report(report);
            }
            Msg::ArgocdCause {
                generation,
                request,
                claim,
                findings,
            } if generation == self.generation && request == self.argocd_request => {
                self.apply_argocd_cause(findings);
                self.clear_claimed_status(claim);
            }
            Msg::ArgocdChildren {
                generation,
                request,
                claim,
                ordinal,
                findings,
            } if generation == self.generation => {
                self.argocd_children_claims.retain(|c| *c != claim);
                self.apply_argocd_children(ordinal, request, findings);
                self.clear_claimed_status(claim);
            }
            Msg::PluginOutput {
                run,
                generation,
                claim,
                title,
                lines,
                warn,
                action,
            } if generation == self.generation && run == self.plugin_run => {
                self.plugin_task = None;
                self.plugin_claim = None;
                let mut lines = lines;
                let visible = self.plugin_activity.as_ref().is_none_or(|a| a.visible);
                if let Some(activity) = &mut self.plugin_activity {
                    activity.finished = Some(activity.started.elapsed());
                    activity.refresh();
                    if warn.is_some() && !activity.view.lines.is_empty() {
                        let mut diagnostics = vec!["[stderr — bounded activity tail]".into()];
                        if activity.dropped > 0 {
                            diagnostics.push("… earlier diagnostics discarded".into());
                        }
                        diagnostics.extend(activity.view.lines.iter().cloned());
                        diagnostics.push(String::new());
                        diagnostics.extend(lines);
                        lines = crate::plugins::bound_lines(diagnostics);
                    }
                    activity.result = Some((title.clone(), lines.clone()));
                    activity.visible = false;
                }
                if visible {
                    self.stop_resource_refresh();
                    self.clear_document_source();
                    self.detail = Scrollable {
                        wrap: self.detail.wrap,
                        ..Scrollable::doc(title, lines)
                    };
                    self.mode = Mode::Detail;
                }
                let suffix = if visible {
                    ""
                } else {
                    " — :plugin-activity to open"
                };
                let failed = warn.is_some();
                let message = format!("{}{suffix}", warn.as_deref().unwrap_or("plugin done"));
                self.set_claimed_status(claim, message.clone(), failed);
                if !visible {
                    if let Some(owner) = &mut self.status_claim
                        && owner.claim == claim
                    {
                        owner.pending = false;
                    }
                    self.borrow_status(message, failed);
                }
                if !failed && matches!(action, Some(crate::plugins::ReportAction::ReloadKubeconfig))
                {
                    self.ctx_reload = true;
                    self.open_contexts();
                }
            }
            Msg::PluginBulkDone {
                run,
                generation,
                claim,
                name,
                ok,
                failed,
            } if generation == self.generation && run == self.plugin_run => {
                self.plugin_task = None;
                self.plugin_claim = None;
                if failed.is_empty() {
                    self.set_claimed_status(claim, format!("plugin {name}: {ok} ok"), false);
                } else {
                    let shown: Vec<&str> = failed.iter().take(3).map(String::as_str).collect();
                    let more = failed.len().saturating_sub(shown.len());
                    let tail = if more > 0 {
                        format!(" (+{more} more)")
                    } else {
                        String::new()
                    };
                    self.set_claimed_status(
                        claim,
                        format!(
                            "plugin {name}: {ok} ok, {} failed — {}{tail}",
                            failed.len(),
                            shown.join("; ")
                        ),
                        true,
                    );
                }
            }
            Msg::DebuggersCleaned {
                generation,
                claim,
                deleted,
                failed,
                cleaned,
            } => {
                if !cleaned.is_empty() {
                    self.launched_node_debuggers
                        .retain(|entry| !cleaned.contains(entry));
                }
                if generation == self.generation {
                    if failed.is_empty() {
                        self.set_claimed_status(
                            claim,
                            format!("removed {deleted} node debugger pod(s)"),
                            false,
                        );
                    } else {
                        let shown: Vec<&str> = failed.iter().take(3).map(String::as_str).collect();
                        self.set_claimed_status(
                            claim,
                            format!(
                                "debug-clean: removed {deleted}, {} failed — {}",
                                failed.len(),
                                shown.join("; ")
                            ),
                            true,
                        );
                    }
                }
            }
            Msg::Bundle {
                generation,
                claim,
                title,
                text,
                filename,
            } if generation == self.generation => {
                self.detail = Scrollable {
                    wrap: self.detail.wrap,
                    title: format!("{title} (:bundle-save to write)"),
                    lines: text.lines().map(String::from).collect(),
                    ..Default::default()
                };
                self.pending_bundle = Some((filename, text));
                self.set_return_mode();
                self.mode = Mode::Detail;
                self.set_claimed_status(claim, "bundle ready — review, then :bundle-save", false);
            }
            Msg::BundleSaved {
                generation,
                claim,
                result,
            } if generation == self.generation => match result {
                Ok(path) => self.set_claimed_status(
                    claim,
                    format!("saved bundle → {}", path.display()),
                    false,
                ),
                Err(e) => self.set_claimed_status(claim, format!("bundle save failed: {e}"), true),
            },
            Msg::FleetRow { generation, row } if generation == self.generation => {
                self.apply_fleet_row(*row);
            }
            Msg::SnapshotSaved {
                generation,
                claim,
                result,
            } if generation == self.generation => match result {
                Ok(path) => self.set_claimed_status(
                    claim,
                    format!("saved snapshot → {}", path.display()),
                    false,
                ),
                Err(e) => {
                    self.set_claimed_status(claim, format!("snapshot save failed: {e}"), true)
                }
            },
            Msg::DocumentEditRead {
                generation,
                request,
                result,
            } if generation == self.generation
                && request == self.document_edit_request
                && self.document_edit_task.is_some() =>
            {
                self.document_edit_task = None;
                self.edit_document_object(result);
            }
            Msg::ResourceEditRead {
                generation,
                epoch,
                request,
                claim,
                kind,
                result,
            } if generation == self.generation
                && epoch == self.context_epoch
                && request == self.document_edit_request
                && self.document_edit_task.is_some() =>
            {
                self.document_edit_task = None;
                self.edit_table_object(claim, kind, result);
            }
            Msg::ResourceEditRead { claim, .. } => {
                self.clear_claimed_status(claim);
            }
            Msg::YamlEditApplied {
                generation,
                claim,
                from_document,
                result,
            } if generation == self.generation => {
                self.yaml_edit_applied(claim, from_document, result);
            }
            Msg::YamlEditApplied {
                result: Err(message),
                ..
            } => self.report_stale_failure(message),
            Msg::SecretEditApplied {
                generation,
                claim,
                result,
            } if generation == self.generation => self.secret_edit_applied(claim, result),
            Msg::SecretEditApplied {
                result: Err(message),
                ..
            } => self.report_stale_failure(message),
            Msg::NativeDescribeReady {
                generation,
                claim,
                result,
            } if generation == self.generation
                && self
                    .describe_source
                    .as_ref()
                    .is_some_and(|(id, _)| *id == claim) =>
            {
                self.describe_task = None;
                match result {
                    Ok((fresh, output)) => {
                        self.detail.title = format!(
                            "{} — describe",
                            fresh.metadata.name.as_deref().unwrap_or_default()
                        );
                        if let Some(source) = self.document_source.as_mut() {
                            source.object = *fresh;
                        }
                        self.detail
                            .replace_lines(output.lines().map(String::from).collect());
                        self.clear_claimed_status(claim);
                    }
                    Err(error) => {
                        self.detail
                            .replace_lines(vec![format!("Describe failed: {error}")].into());
                        self.set_claimed_status(claim, error, true);
                    }
                }
            }
            Msg::DescribeReady {
                generation,
                claim,
                title,
                lines,
                warn,
            } if generation == self.generation
                && self
                    .describe_source
                    .as_ref()
                    .is_some_and(|(id, _)| *id == claim) =>
            {
                self.describe_task = None;
                if warn.is_some()
                    && let Some(source) = self.document_source.as_mut()
                {
                    source.view = refresh::RefreshView::Yaml {
                        managed_fields: false,
                    };
                }
                self.detail.yaml = warn.is_some();
                self.detail.title = title;
                self.detail.replace_lines(lines.into());
                match warn {
                    Some(warning) => self.set_claimed_status(claim, warning, true),
                    None => self.clear_claimed_status(claim),
                }
            }
            Msg::Detail {
                generation,
                claim,
                title,
                lines,
                warn,
            } if generation == self.generation => {
                self.stop_resource_refresh();
                self.clear_document_source();
                self.detail = Scrollable {
                    wrap: self.detail.wrap,
                    title,
                    lines: lines.into(),
                    ..Default::default()
                };
                self.mode = Mode::Detail;
                match warn {
                    Some(w) => self.set_claimed_status(claim, w, true),
                    // The "describing X…" progress flash has served its
                    // purpose once the document arrives.
                    None => self.clear_claimed_status(claim),
                }
            }
            Msg::Diff {
                generation,
                request,
                claim,
                title,
                lines,
                warn,
            } if generation == self.generation
                && request == self.rollout_preview
                && self.mode == Mode::Table =>
            {
                self.stop_resource_refresh();
                self.clear_document_source();
                self.detail = Scrollable {
                    wrap: self.detail.wrap,
                    title,
                    lines: lines.into(),
                    ..Default::default()
                };
                self.mode = Mode::Diff;
                match warn {
                    Some(w) => self.set_claimed_status(claim, w, false),
                    None => self.clear_claimed_status(claim),
                }
            }
            // A newer preview, a rollback confirmation, or another view took
            // over while this one was reading the workload.
            Msg::Diff { claim, .. } => self.clear_claimed_status(claim),
            Msg::CrossDiff {
                epoch,
                generation,
                request,
                claim,
                title,
                result,
            } => {
                self.finish_cross_diff(epoch, generation, request, claim, title, result);
            }
            Msg::ResourceRefresh { generation, result }
                if generation == self.refresh_generation
                    && (self.refresh_task.is_some()
                        || self.managed_fields_task.is_some()
                        || self.document_reload_task.is_some())
                    && self.resource_refresh_available() =>
            {
                let reload = self.document_reload_task.take().is_some();
                let one_shot = self.managed_fields_task.take().is_some();
                match result {
                    Ok(content) => {
                        self.apply_resource_refresh(content);
                        if one_shot {
                            self.set_flash("managedFields: on");
                        }
                    }
                    Err(error) => {
                        self.stop_resource_refresh();
                        if one_shot {
                            if let Some(source) = self.document_source.as_mut() {
                                source.view = refresh::RefreshView::Yaml {
                                    managed_fields: false,
                                };
                            }
                            self.flash_warn(&format!("cannot show managedFields: {error}"));
                        } else if reload {
                            self.flash_warn(&format!("cannot reload after edit: {error}"));
                        } else {
                            self.flash_warn(&format!("refresh stopped: {error}"));
                        }
                    }
                }
            }
            Msg::Events {
                generation,
                title,
                lines,
            } if generation == self.event_gen => self.show_events(title, lines),
            Msg::TransferProgress {
                generation,
                claim,
                done,
                total,
            } if generation == self.generation => self.update_transfer(claim, done, total),
            Msg::TransferDone {
                generation,
                claim,
                result,
            } => {
                // The bar is dropped whatever the generation: a copy that
                // started before a context switch still has a row registered
                // against it, and this is the only message that ends one.
                self.end_transfer(claim);
                if generation == self.generation {
                    match result {
                        Ok(summary) => {
                            self.set_claimed_status(claim, summary, false);
                            // A copy made in the PVC browser changed one of
                            // the two panes; show the file where it landed.
                            self.refresh_pvc_panes();
                        }
                        Err(e) => self.set_claimed_status(claim, format!("cp failed: {e}"), true),
                    }
                }
            }
            // Deliberately not generation-guarded: a helper pod may already
            // exist by the time this lands, and the stale branch is the only
            // thing that can clean it up.
            Msg::PvcTarget {
                generation,
                run,
                namespace,
                context,
                claim,
                result,
            } => {
                if generation == self.generation {
                    self.handle_pvc_target(run, namespace, claim, result);
                } else {
                    self.discard_pvc_target(namespace, context, result);
                }
            }
            Msg::PvcRecovery {
                generation,
                run,
                result,
            } => {
                if generation == self.generation {
                    self.handle_pvc_recovery(run, result);
                } else if run == self.pvc.run {
                    self.pvc.loading = false;
                }
            }
            Msg::PvcListing {
                generation,
                run,
                path,
                result,
            } => {
                if generation == self.generation {
                    self.handle_pvc_listing(run, path, result);
                } else if run == self.pvc.run {
                    // A watch restart under an in-flight listing. The result
                    // belongs to a generation that is over, but the pane is
                    // still waiting on it — without this it says "loading…"
                    // until the user presses `r`.
                    self.pvc.loading = false;
                }
            }
            Msg::PvcHelpersCleaned {
                generation,
                claim,
                deleted,
                failed,
            } if generation == self.generation => {
                if failed.is_empty() {
                    self.set_claimed_status(
                        claim,
                        format!("removed {deleted} PVC helper pod(s)"),
                        false,
                    );
                } else {
                    let shown: Vec<&str> = failed.iter().take(3).map(String::as_str).collect();
                    self.set_claimed_status(
                        claim,
                        format!(
                            "pvc-clean: removed {deleted}, {} failed — {}",
                            failed.len(),
                            shown.join("; ")
                        ),
                        true,
                    );
                }
            }
            Msg::Saved {
                generation,
                claim,
                what,
                result,
            } if generation == self.generation => match result {
                Ok(path) => self.set_claimed_status(
                    claim,
                    format!("saved {what} → {}", path.display()),
                    false,
                ),
                Err(e) => self.set_claimed_status(claim, format!("save failed: {e}"), true),
            },
            Msg::ClipboardCopied {
                generation,
                claim,
                copied,
                osc52,
                success,
                failure,
            } if generation == self.generation => {
                if copied {
                    if let Some(seq) = osc52 {
                        self.pending_osc52 = Some(seq);
                    }
                    self.set_claimed_status(claim, success, false);
                } else {
                    self.set_claimed_status(claim, failure, true);
                }
            }
            Msg::Namespaces {
                generation,
                request,
                list,
            } if generation == self.generation && request >= self.ns_list_applied => {
                self.ns_list_applied = request;
                let names = self.filtered_namespaces();
                let keep = self.ns_state.selected().unwrap_or(0);
                let selected = names.get(keep);
                self.ns_list = list;
                let names = self.filtered_namespaces();
                let index = selected
                    .and_then(|selected| names.iter().position(|n| n == selected))
                    .unwrap_or_else(|| keep.min(names.len().saturating_sub(1)));
                self.ns_state.select(Some(index));
                if self.mode == Mode::Command && !self.cmd_navigated {
                    self.update_suggestions();
                }
            }
            Msg::Contexts { generation, list } if generation == self.generation => {
                self.all_contexts = list.clone();
                if list.is_empty() {
                    self.mode = Mode::Table;
                    self.flash_warn("no contexts found in kubeconfig");
                } else {
                    let cur = self.cluster.context.clone();
                    let idx = list.iter().position(|c| *c == cur).unwrap_or(0);
                    self.ctx_list = list;
                    self.ctx_state.select(Some(idx));
                }
            }
            Msg::ContextBadges {
                generation,
                request,
                badges,
            } if generation == self.generation && request == self.ctx_badge_request => {
                self.ctx_badges = badges;
            }
            Msg::ContextRenamed {
                generation,
                claim,
                old,
                new,
                result,
            } if generation == self.generation => match result {
                Ok(()) => {
                    // Patch the cached lists in place — kubectl already
                    // rewrote the kubeconfig, so a re-read would say the same.
                    for list in [&mut self.ctx_list, &mut self.all_contexts] {
                        if let Some(c) = list.iter_mut().find(|c| **c == old) {
                            *c = new.clone();
                        }
                        list.sort();
                    }
                    // Keep the row's badge until the new name's overrides
                    // are resolved, which also drops any result in flight.
                    if let Some(badge) = self.ctx_badges.remove(&old) {
                        self.ctx_badges.insert(new.clone(), badge);
                    }
                    self.refresh_context_badges();
                    if self.mode == Mode::Contexts {
                        let idx = self.filtered_contexts().iter().position(|c| *c == new);
                        self.ctx_state.select(Some(idx.unwrap_or(0)));
                    }
                    // The live connection is unaffected; only the name moves.
                    if self.cluster.context == old {
                        self.cluster.context = new.clone();
                        self.cluster.rename_cli_context(&old, &new);
                        if let Some(recents) = self.recent_namespaces.remove(&old) {
                            self.recent_namespaces.insert(new.clone(), recents);
                        }
                    }
                    self.set_claimed_status(claim, format!("renamed context {old} → {new}"), false);
                }
                Err(e) => self.set_claimed_status(claim, format!("rename failed: {e}"), true),
            },
            Msg::ContextSwitched {
                generation,
                name,
                result,
            } if generation == self.generation => {
                self.context_switch_target = None;
                match result {
                    Ok(cluster) => self.apply_context_switch(name, cluster),
                    Err(e) => {
                        // Never connected anywhere yet — put the picker back up
                        // instead of stranding the user on an empty table.
                        if !self.cluster.connected {
                            self.open_contexts();
                        }
                        // Whatever the switch was for waits on the answer: an
                        // authenticated retry still lands there.
                        if !(e.needs_input && self.offer_authentication(name, true)) {
                            self.abandon_switch_destination();
                        }
                        // Last, so a view the abandoned jump reopens keeps it.
                        self.flash_warn(&format!("context switch failed: {e}"));
                    }
                }
            }
            Msg::Rediscovered {
                epoch,
                request,
                result,
            } if epoch == self.context_epoch && request == self.rediscovery_request => {
                self.apply_rediscovery(result);
            }
            Msg::CredentialsRenewed { attempt, result } => {
                self.apply_renewed_credentials(attempt, result);
            }
            Msg::PortForwardUpdate => {
                self.reap_port_forwards();
            }
            Msg::PreviewReady {
                epoch,
                generation,
                request,
                mode,
                content,
            } => {
                self.receive_preview(epoch, generation, request, mode, content);
            }
            _ => {} // stale generation, drop
        }
        if self.finish_filter_reselect() {
            if self.filter_reselect.is_none() {
                MessageSelection::FilterReselected
            } else {
                MessageSelection::Unchanged
            }
        } else if preserve_selection {
            MessageSelection::Restore
        } else {
            MessageSelection::Unchanged
        }
    }
}
