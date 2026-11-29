use super::*;

use futures_util::stream::{self, StreamExt};

use crate::argocd::{self, Destination, Evidence};
use crate::explain::{Finding, Level, Target};
use crate::store::ArgocdReport;

/// Lowercased `(kind, group)` -> lowercased plural, resolved up front because
/// the spawned gather has no access to the cluster registry.
type KindPlurals = HashMap<(String, String), String>;

fn plural_of(plurals: &KindPlurals, kind: &str, group: &str) -> Option<String> {
    plurals
        .get(&(kind.to_lowercase(), group.to_lowercase()))
        .cloned()
}

/// How often the Argo CD view re-reads an Application while it syncs.
const FOLLOW_INTERVAL: Duration = Duration::from_secs(2);

/// Kubernetes caps a label value here, which is where Argo truncates a long
/// Application name.
const LABEL_VALUE_MAX: usize = 63;

/// Page size and page cap for the truncated-label fallback scan.
const PREFIX_SCAN_PAGE: u32 = 500;
const PREFIX_SCAN_PAGES: usize = 20;

pub(super) struct RemoteJump {
    pub resource: argocd::ManagedResource,
    pub back: ArgocdReturn,
}

/// What `esc` reopens after a jump: the Argo CD view, its table, and the row.
#[derive(Clone)]
pub(super) struct ArgocdReturn {
    pub context: String,
    pub server: String,
    pub source: DynamicObject,
    pub kind: crate::k8s::Kind,
    pub namespace: String,
    pub filter: String,
    pub row: usize,
    /// What `esc` out of the reopened view returns to (Xray, Explain, …).
    pub return_mode: Mode,
}

impl App {
    /// Open the Argo CD view for the selection: sync and health state, source,
    /// the objects it manages, and what blocks a sync. Works on an Application
    /// directly, or on anything Argo manages, whose tracking metadata names the
    /// Application to look up. Findings arrive as [`Msg::Argocd`].
    pub fn open_argocd(&mut self) {
        if self.kind.is_none() {
            self.flash_warn("select a resource first");
            return;
        }
        if self
            .cluster
            .resolve_in_group("Application", ARGOCD_GROUP)
            .is_none()
        {
            self.flash_warn("this cluster has no Argo CD Application CRD");
            return;
        }
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            self.flash_warn("Argo CD view is not available for Helm releases");
            return;
        }
        let Some(obj) = self.selected() else {
            self.flash_warn("no selection for the Argo CD view");
            return;
        };
        self.show_argocd(obj);
    }

    pub(super) fn show_argocd(&mut self, obj: DynamicObject) {
        self.set_return_mode();
        let name = obj.metadata.name.clone().unwrap_or_default();
        self.argocd_title = format!("{name} — Argo CD");
        self.argocd_items.clear();
        self.argocd_state.select(None);
        // `⏎` during the load must not report the previous Application's
        // cluster.
        self.argocd_destination = Destination::Current;
        self.argocd_subject = None;
        self.argocd_marked.clear();
        self.argocd_reselect = None;
        self.cancel_explain_request();
        self.argocd_source = Some(obj);
        self.argocd_source_kind = self.kind.clone();
        self.mode = Mode::Argocd;
        self.spawn_argocd(false);
    }

    /// The kubeconfig as seen now, for resolving destinations.
    fn context_index(&self) -> crate::k8s::ContextIndex {
        #[cfg(test)]
        if let Some(index) = &self.context_index_override {
            return index.clone();
        }
        crate::k8s::ContextIndex::read()
    }

    /// `r` in the Argo CD view: re-gather for the same selection.
    pub(super) fn refresh_argocd(&mut self) {
        if self.argocd_source.is_some() {
            self.spawn_argocd(false);
        }
    }

    /// Quiet re-gather triggered after a child Application action lands, so
    /// the cursor stays on its row and the updated sync state appears in place.
    pub(super) fn refresh_argocd_quiet(&mut self) {
        if self.argocd_source.is_some() {
            self.spawn_argocd(true);
        }
    }

    /// Called every second: while the Application in the open Argo CD view is
    /// syncing, re-read it so the Sync operation section follows along.
    pub fn follow_argocd_operation(&mut self) {
        self.follow_argocd_operation_at(std::time::Instant::now());
    }

    pub(super) fn follow_argocd_operation_at(&mut self, now: std::time::Instant) {
        let due = self
            .argocd_gathered_at
            .is_some_and(|at| now.saturating_duration_since(at) >= FOLLOW_INTERVAL);
        // A re-gather rebuilds every row, which would fold away what the user
        // expanded, so following waits until nothing is.
        if self.mode == Mode::Argocd
            && self.argocd_following
            && !self.argocd_pending
            && self.argocd_expanded.is_empty()
            && self.argocd_cause_claim.is_none()
            && due
        {
            self.spawn_argocd(true);
        }
    }

    /// `quiet` is the follow-up read while a sync runs: no progress message,
    /// and the cursor stays on its row.
    fn spawn_argocd(&mut self, quiet: bool) {
        let Some(obj) = self.argocd_source.clone() else {
            return;
        };
        let Some(kind) = self
            .argocd_source_kind
            .clone()
            .or_else(|| self.kind.clone())
        else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let subject = format!("{}/{name}", kind.ar.kind);
        let title = self.argocd_title.clone();
        let self_is_app = Self::is_argocd_app_kind(&kind);
        let self_is_appset = Self::is_argocd_kind(&kind) && !self_is_app;
        // Resolved here: the spawned task has no cluster registry. An
        // ApplicationSet report never fetches an Application, so it does not
        // need the CRD.
        let app_kind = self.cluster.resolve_in_group("Application", ARGOCD_GROUP);
        if app_kind.is_none() && !self_is_appset {
            return;
        }

        let plurals: KindPlurals = self.cluster.kind_plurals();
        let current_server = self.cluster.cluster_url.clone();
        // Read here, not in the gather: parsing the kubeconfig is blocking file
        // I/O and has no business on a tokio worker.
        let contexts = self.context_index();
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let claim = (!quiet).then(|| self.claim_status(format!("Argo CD: {}…", subject)));

        // A re-gather rebuilds every finding, so nothing stays expanded.
        self.argocd_expanded.clear();
        self.cancel_argocd_children();
        if let Some(stale) = self.argocd_cause_claim.take() {
            self.clear_claimed_status(stale);
        }
        if let Some(claim) = claim {
            self.argocd_claim = Some(claim);
            self.argocd_causes = None;
        }
        self.argocd_pending = true;
        self.argocd_request = self.argocd_request.wrapping_add(1);
        let request = self.argocd_request;
        tokio::spawn(async move {
            let gathered: Result<_, String> = async {
                // Re-read so the report reflects the cluster now, not whatever
                // the watch last delivered.
                let selection = report_source(&client, &kind.ar, kind.namespaced, &obj).await?;

                // An ApplicationSet has no owning Application and nothing
                // `describe` expects — it names generators and produced
                // Applications, not a sync/health rollup.
                if self_is_appset {
                    let mut resources = argocd::managed_resources(&selection);
                    for r in &mut resources {
                        if let Some(plural) = plural_of(&plurals, &r.kind, &r.group) {
                            r.plural = plural;
                        }
                    }
                    let child_syncing = match &app_kind {
                        Some(kind) => {
                            enrich_child_applications(&client, &kind.ar, &mut resources).await
                        }
                        None => false,
                    };
                    let findings =
                        argocd::describe_applicationset(&selection, &subject, &resources);
                    let argocd_subject = Some(argocd::ArgocdSubject {
                        is_app: false,
                        name: selection.metadata.name.clone().unwrap_or_default(),
                        namespace: selection.metadata.namespace.clone().unwrap_or_default(),
                    });
                    return Ok((
                        selection,
                        argocd_subject,
                        findings,
                        Destination::Current,
                        resources,
                        child_syncing,
                    ));
                }
                let Some(app_kind) = app_kind else {
                    return Err("this cluster has no Argo CD Application CRD".to_string());
                };

                // Either the selection is the Application, or its tracking
                // metadata names one to fetch.
                let (via, owner, app) = if self_is_app {
                    (None, None, Some(selection.clone()))
                } else {
                    let owner = argocd::owner_ref(&selection);
                    let app = match &owner {
                        Some(r) => {
                            let subject = (
                                kind.ar.kind.as_str(),
                                kind.ar.group.as_str(),
                                selection.metadata.namespace.as_deref().unwrap_or_default(),
                                selection.metadata.name.as_deref().unwrap_or_default(),
                            );
                            fetch_application(&client, &app_kind.ar, r, subject).await?
                        }
                        None => None,
                    };
                    (Some(subject.clone()), owner, app)
                };

                let argocd_subject = app.as_ref().map(|a| argocd::ArgocdSubject {
                    is_app: true,
                    name: a.metadata.name.clone().unwrap_or_default(),
                    namespace: a.metadata.namespace.clone().unwrap_or_default(),
                });
                let subject = match &app {
                    Some(a) => format!(
                        "{}/{}",
                        app_kind.ar.kind,
                        a.metadata.name.clone().unwrap_or_default()
                    ),
                    None => subject,
                };
                let destination = app
                    .as_ref()
                    .map(|a| resolve_destination(a, &current_server, &contexts))
                    .unwrap_or(Destination::Current);
                let mut resources = app
                    .as_ref()
                    .map(argocd::managed_resources)
                    .unwrap_or_default();
                for r in &mut resources {
                    if let Some(plural) = plural_of(&plurals, &r.kind, &r.group) {
                        r.plural = plural;
                    }
                }
                let child_syncing = if destination == Destination::Current {
                    enrich_child_applications(&client, &app_kind.ar, &mut resources).await
                } else {
                    false
                };
                let mut sync_results = app.as_ref().map(argocd::sync_results).unwrap_or_default();
                // These rows open through the plural alone, and kind names
                // collide across groups, so the group goes with it.
                for r in &mut sync_results {
                    if let Some(plural) = plural_of(&plurals, &r.kind, &r.group) {
                        r.plural = if r.group.is_empty() {
                            plural
                        } else {
                            format!("{plural}.{}", r.group.to_lowercase())
                        };
                    }
                }
                let following =
                    app.as_ref().is_some_and(argocd::operation_in_flight) || child_syncing;
                let ev = Evidence {
                    subject,
                    via,
                    owner,
                    destination_namespace: app
                        .as_ref()
                        .map(|a| argocd::destination_namespace(a).to_string())
                        .unwrap_or_default(),
                    destination: destination.clone(),
                    resources,
                    sync_results,
                    app,
                };
                let findings = argocd::describe(&ev, crate::columns::now_secs());
                Ok((
                    selection,
                    argocd_subject,
                    findings,
                    destination,
                    ev.resources,
                    following,
                ))
            }
            .await;
            // Not `report_result`: the destination travels with the findings so
            // the view can explain an absent jump target.
            let (source, subject, findings, destination, resources, following) = match gathered {
                Ok((source, subject, findings, destination, resources, following)) => (
                    Some(Box::new(source)),
                    subject,
                    findings,
                    destination,
                    resources,
                    following,
                ),
                Err(error) => {
                    let mut findings = Vec::new();
                    prepend_warn_finding(&mut findings, Some(error));
                    (
                        None,
                        None,
                        findings,
                        Destination::Current,
                        Vec::new(),
                        false,
                    )
                }
            };
            let _ = tx
                .send(Msg::Argocd {
                    generation: genr,
                    request,
                    report: ArgocdReport {
                        claim,
                        title,
                        source,
                        subject,
                        destination,
                        findings,
                        resources,
                        following,
                    },
                })
                .await;
        });
    }

    pub(super) fn cancel_argocd_request(&mut self) {
        self.argocd_request = self.argocd_request.wrapping_add(1);
        self.argocd_pending = false;
        self.argocd_reselect = None;
        self.argocd_refresh_claims.clear();
        if let Some(claim) = self.argocd_claim.take() {
            self.clear_claimed_status(claim);
        }
        // The cause search outlives the report it belongs to, and its result is
        // dropped by the request guard, so nothing else would take the status back.
        if let Some(claim) = self.argocd_cause_claim.take() {
            self.clear_claimed_status(claim);
        }
        self.cancel_argocd_children();
    }

    fn cancel_argocd_children(&mut self) {
        // The expanded set is cleared by the next gather, not here: leaving the
        // view to open a managed resource must not forget what was open.
        for claim in std::mem::take(&mut self.argocd_children_claims) {
            self.clear_claimed_status(claim);
        }
    }

    pub(super) fn key_argocd(&mut self, key: KeyInput) {
        let len = self.argocd_items.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) => {
                if !self.argocd_marked.is_empty() {
                    self.argocd_marked.clear();
                } else {
                    self.mode = self.return_mode;
                    if self.return_mode == Mode::Table {
                        self.restore_selection();
                    }
                }
            }
            (Some(Action::Close), _) => {
                self.argocd_marked.clear();
                self.mode = self.return_mode;
                if self.return_mode == Mode::Table {
                    self.restore_selection();
                }
            }
            (Some(Action::Down), _) => findings_step(
                &mut self.argocd_state,
                &self.argocd_items,
                &mut self.findings_scroll,
                true,
            ),
            (Some(Action::Up), _) => findings_step(
                &mut self.argocd_state,
                &self.argocd_items,
                &mut self.findings_scroll,
                false,
            ),
            (Some(Action::First), _) if len > 0 => self.argocd_state.select(Some(0)),
            (Some(Action::Last), _) if len > 0 => self.argocd_state.select(Some(len - 1)),
            (Some(Action::Refresh), _) => self.refresh_argocd(),
            (Some(Action::Wrap), _) => self.toggle_findings_wrap(),
            (Some(Action::DiscoverChildren), _) => self.toggle_argocd_children(),
            (Some(Action::Mark), _) => self.toggle_argocd_mark(),
            (Some(Action::ActionMenu), _) => self.request_argocd_action_menu(),
            (Some(Action::SyncSelected), _) => self.request_argocd_selective_sync_menu(),
            (Some(Action::Accept), _) => {
                let selected = self
                    .argocd_state
                    .selected()
                    .and_then(|i| self.argocd_items.get(i));
                match selected.and_then(|f| f.target.clone()) {
                    // A managed row opens the same way here as in another
                    // cluster, so `esc` comes back to this view either way.
                    Some(_) if self.managed_jump_here().is_some() => {
                        let jump = self.managed_jump_here().unwrap();
                        let context = self.cluster.context.clone();
                        self.open_remote_managed_resource(jump, &context);
                    }
                    Some(t) => self.navigate_to_target(&t),
                    None => self.jump_to_remote_managed_resource(),
                }
            }
            _ => {}
        }
        if !matches!(self.mode, Mode::Argocd | Mode::FluxMenu) {
            self.cancel_argocd_request();
        }
    }

    /// `space` in the Argo CD view: mark or unmark a direct managed resource
    /// row (leaving the cursor in place, like the table view).
    fn toggle_argocd_mark(&mut self) {
        let Some(reference) = self
            .argocd_state
            .selected()
            .and_then(|index| self.managed_row_ordinal(index))
            .and_then(|ordinal| self.argocd_resources.get(ordinal))
            .map(argocd::ManagedResource::resource_ref)
        else {
            self.flash_warn("only managed resource rows can be marked");
            return;
        };
        if !self.argocd_marked.remove(&reference) {
            self.argocd_marked.insert(reference);
        }
    }

    /// Whether row `index` in `:argocd` is currently marked with `space`.
    pub fn argocd_row_marked(&self, index: usize) -> bool {
        if self.argocd_marked.is_empty() {
            return false;
        }
        self.managed_row_ordinal(index)
            .and_then(|ordinal| self.argocd_resources.get(ordinal))
            .is_some_and(|r| self.argocd_marked.contains(&r.resource_ref()))
    }

    /// Marked managed resources in display order, capped at the listed rows.
    fn argocd_marked_resources(&self) -> Vec<argocd::ManagedResource> {
        self.argocd_resources
            .iter()
            .take(argocd::MAX_LISTED)
            .filter(|r| self.argocd_marked.contains(&r.resource_ref()))
            .cloned()
            .collect()
    }

    fn deny_remote_argocd_children(&mut self, subject: &str, plural: bool) -> bool {
        let (verb, do_not) = if plural {
            ("live", "do")
        } else {
            ("lives", "does")
        };
        match &self.argocd_destination {
            Destination::Current => false,
            Destination::Context(ctx) => {
                self.flash_warn(&format!(
                    "{subject} {verb} in {ctx}; press ⏎ to open it there first"
                ));
                true
            }
            Destination::Unresolved(server) if !server.is_empty() => {
                self.flash_warn(&format!(
                    "{subject} {verb} in {server}, which no kubeconfig context serves"
                ));
                true
            }
            Destination::Unresolved(_) => {
                self.flash_warn(&format!("{subject} {do_not} not live in this cluster"));
                true
            }
        }
    }

    /// `t` in the Argo CD view: act on marked local child Applications or
    /// ApplicationSets, on the current Application/ApplicationSet when row 0
    /// is selected, or on the selected local child Application/ApplicationSet.
    fn request_argocd_action_menu(&mut self) {
        if self.deny_readonly() {
            return;
        }
        if !self.argocd_marked.is_empty() {
            let marked = self.argocd_marked_resources();
            if marked.is_empty() {
                self.argocd_marked.clear();
            } else {
                let all_apps = marked
                    .iter()
                    .all(|r| r.group == ARGOCD_GROUP && r.kind == "Application");
                let all_appsets = marked
                    .iter()
                    .all(|r| r.group == ARGOCD_GROUP && r.kind == "ApplicationSet");
                if !all_apps && !all_appsets {
                    let all_argo = marked.iter().all(|r| {
                        r.group == ARGOCD_GROUP
                            && matches!(r.kind.as_str(), "Application" | "ApplicationSet")
                    });
                    if all_argo {
                        self.flash_warn("cannot mix marked Applications and ApplicationSets for t");
                    } else if self.argocd_subject.as_ref().is_some_and(|s| s.is_app) {
                        self.flash_warn(
                            "t only applies to Application or ApplicationSet rows (use s to sync marked resources in the current Application)",
                        );
                    } else {
                        self.flash_warn("t only applies to Application or ApplicationSet rows");
                    }
                    return;
                }
                let subject = if marked.len() == 1 {
                    marked[0].name.as_str()
                } else {
                    "marked resources"
                };
                if self.deny_remote_argocd_children(subject, marked.len() != 1) {
                    return;
                }
                if let Some(missing) = marked.iter().find(|r| r.namespace.is_empty()) {
                    self.flash_warn(&format!("{} has no namespace", missing.name));
                    return;
                }
                let kind_name = marked[0].kind.as_str();
                let Some(kind) = self.cluster.resolve_in_group(kind_name, ARGOCD_GROUP) else {
                    self.flash_warn(&format!("this cluster has no Argo CD {kind_name} CRD"));
                    return;
                };
                self.action_menu_targets =
                    marked.into_iter().map(|r| (r.name, r.namespace)).collect();
                self.action_menu_objects.clear();
                self.action_menu_kind = Some(kind);
                self.action_menu_selective.clear();
                self.action_menu_return = Mode::Argocd;
                self.flux_menu_state.select(Some(0));
                self.mode = Mode::FluxMenu;
                return;
            }
        }

        if self.argocd_state.selected() == Some(0) {
            let Some(subj) = self.argocd_subject.clone() else {
                self.flash_warn(
                    "select the root Application or a child Application/ApplicationSet row for actions",
                );
                return;
            };
            if subj.namespace.is_empty() {
                self.flash_warn(&format!("{} has no namespace", subj.name));
                return;
            }
            let kind_name = if subj.is_app {
                "Application"
            } else {
                "ApplicationSet"
            };
            let Some(kind) = self.cluster.resolve_in_group(kind_name, ARGOCD_GROUP) else {
                self.flash_warn(&format!("this cluster has no Argo CD {kind_name} CRD"));
                return;
            };
            self.action_menu_targets = vec![(subj.name, subj.namespace)];
            self.action_menu_objects.clear();
            self.action_menu_kind = Some(kind);
            self.action_menu_selective.clear();
            self.action_menu_return = Mode::Argocd;
            self.flux_menu_state.select(Some(0));
            self.mode = Mode::FluxMenu;
            return;
        }

        let selected_managed = self
            .argocd_state
            .selected()
            .and_then(|index| self.managed_row_ordinal(index))
            .and_then(|ordinal| self.argocd_resources.get(ordinal))
            .cloned();
        let Some(resource) = selected_managed.as_ref().filter(|r| {
            r.group == ARGOCD_GROUP && matches!(r.kind.as_str(), "Application" | "ApplicationSet")
        }) else {
            if selected_managed.is_some() && self.argocd_subject.as_ref().is_some_and(|s| s.is_app)
            {
                self.flash_warn(
                    "select the root Application or a child Application/ApplicationSet row for t (use s to sync this resource)",
                );
            } else {
                self.flash_warn(
                    "select the root Application or a child Application/ApplicationSet row for actions",
                );
            }
            return;
        };
        if self.deny_remote_argocd_children(&resource.name, false) {
            return;
        }
        if resource.namespace.is_empty() {
            self.flash_warn(&format!("{} has no namespace", resource.name));
            return;
        }
        let Some(kind) = self.cluster.resolve_in_group(&resource.kind, ARGOCD_GROUP) else {
            self.flash_warn(&format!(
                "this cluster has no Argo CD {} CRD",
                resource.kind
            ));
            return;
        };
        self.action_menu_targets = vec![(resource.name.clone(), resource.namespace.clone())];
        self.action_menu_objects.clear();
        self.action_menu_kind = Some(kind);
        self.action_menu_selective.clear();
        self.action_menu_return = Mode::Argocd;
        self.flux_menu_state.select(Some(0));
        self.mode = Mode::FluxMenu;
    }

    /// `s` in the Argo CD view: selectively sync the marked managed resources
    /// (or the selected managed resource) in the current Application via
    /// `operation.sync.resources`.
    fn request_argocd_selective_sync_menu(&mut self) {
        if self.deny_readonly() {
            return;
        }
        let Some(subj) = self.argocd_subject.clone() else {
            self.flash_warn("no Argo CD Application to sync");
            return;
        };
        if !subj.is_app {
            self.flash_warn("selective sync applies to Applications, not ApplicationSets");
            return;
        }
        if subj.namespace.is_empty() {
            self.flash_warn(&format!("{} has no namespace", subj.name));
            return;
        }
        let Some(kind) = self.cluster.resolve_in_group("Application", ARGOCD_GROUP) else {
            self.flash_warn("this cluster has no Argo CD Application CRD");
            return;
        };
        let selected: Vec<argocd::ResourceRef> = if !self.argocd_marked.is_empty() {
            self.argocd_marked_resources()
                .into_iter()
                .map(|r| r.resource_ref())
                .collect()
        } else if let Some(resource) = self
            .argocd_state
            .selected()
            .and_then(|index| self.managed_row_ordinal(index))
            .and_then(|ordinal| self.argocd_resources.get(ordinal))
        {
            vec![resource.resource_ref()]
        } else {
            if self.argocd_state.selected() == Some(0) {
                self.flash_warn(
                    "select or mark managed resources to sync (use t on row 0 to sync the whole Application)",
                );
            } else {
                self.flash_warn("select or mark managed resources to sync");
            }
            return;
        };
        if selected.is_empty() {
            self.argocd_marked.clear();
            self.flash_warn("select or mark managed resources to sync");
            return;
        }
        self.action_menu_targets = vec![(subj.name, subj.namespace)];
        self.action_menu_objects.clear();
        self.action_menu_kind = Some(kind);
        self.action_menu_selective = selected;
        self.action_menu_return = Mode::Argocd;
        self.flux_menu_state.select(Some(0));
        self.mode = Mode::FluxMenu;
    }

    /// Whether the open Argo CD view lists any local child Application or
    /// ApplicationSet that `t` can act on.
    pub fn argocd_has_child_actions(&self) -> bool {
        self.argocd_destination == Destination::Current
            && self
                .argocd_resources
                .iter()
                .take(argocd::MAX_LISTED)
                .any(|r| {
                    r.group == ARGOCD_GROUP
                        && matches!(r.kind.as_str(), "Application" | "ApplicationSet")
                        && !r.namespace.is_empty()
                })
    }

    /// Whether the open Argo CD view has an Application or ApplicationSet
    /// target that `t` can act on (row 0 or a local child).
    pub fn argocd_can_act(&self) -> bool {
        self.argocd_subject
            .as_ref()
            .is_some_and(|s| !s.namespace.is_empty())
            || self.argocd_has_child_actions()
    }

    /// Whether the open Argo CD view has managed resources that `s` can
    /// selectively sync in the current Application.
    pub fn argocd_can_selective_sync(&self) -> bool {
        self.argocd_subject
            .as_ref()
            .is_some_and(|s| s.is_app && !s.namespace.is_empty())
            && !self.argocd_resources.is_empty()
    }

    /// Whether the open Argo CD view lists any managed resources that `space`
    /// can mark.
    pub fn argocd_has_managed_resources(&self) -> bool {
        !self.argocd_resources.is_empty()
    }

    /// Switch to the destination context and open the selected managed
    /// resource there once the connection lands.
    fn jump_to_remote_managed_resource(&mut self) {
        let Destination::Context(context) = self.argocd_destination.clone() else {
            self.flash_warn(&self.no_jump_reason());
            return;
        };
        let Some(jump) = self.managed_jump_here() else {
            self.flash_warn(&self.no_jump_reason());
            return;
        };
        self.mode = Mode::Table;
        // Reload rather than switch: the destination may carry the connected
        // context's name while the kubeconfig now points it at another server.
        self.switch_context_inner(context, true);
        self.pending_resource_query = None;
        self.pending_bookmark = None;
        self.pending_workspace = None;
        self.pending_argocd_return = None;
        self.pending_argocd_target = Some(jump);
    }

    fn managed_jump_here(&self) -> Option<RemoteJump> {
        let row = self.managed_row_ordinal(self.argocd_state.selected()?)?;
        Some(RemoteJump {
            resource: self.argocd_resources.get(row)?.clone(),
            back: ArgocdReturn {
                context: self.cluster.context.clone(),
                server: self.cluster.cluster_url.clone(),
                source: self.argocd_source.clone()?,
                kind: self
                    .argocd_source_kind
                    .clone()
                    .or_else(|| self.kind.clone())?,
                namespace: self.namespace.clone(),
                filter: self.filter.clone(),
                row,
                return_mode: self.return_mode,
            },
        })
    }

    /// `esc` at the root of a view a jump opened: switch back if needed and
    /// reopen the Argo CD view.
    pub(super) fn return_to_argocd(&mut self, back: ArgocdReturn) {
        if back.context == self.cluster.context
            && back.server == self.cluster.cluster_url
            && self.cluster.connected
        {
            self.reopen_argocd(back);
            return;
        }
        self.switch_context_inner(back.context.clone(), true);
        self.pending_resource_query = None;
        self.pending_bookmark = None;
        self.pending_workspace = None;
        self.pending_argocd_target = None;
        self.pending_argocd_return = Some(back);
    }

    pub(super) fn reopen_argocd(&mut self, back: ArgocdReturn) {
        let ArgocdReturn {
            source,
            kind,
            namespace,
            filter,
            row,
            return_mode,
            ..
        } = back;
        self.set_root_view(kind);
        self.namespace = namespace;
        self.filter = filter;
        self.record_history();
        self.start_watch();
        self.show_argocd(source);
        self.return_mode = return_mode;
        self.argocd_reselect = Some(row);
    }

    /// Open a managed resource as a root view scoped to its name, in the
    /// cluster now connected. A kind it does not know falls back to pods.
    pub(super) fn open_remote_managed_resource(&mut self, jump: RemoteJump, context: &str) {
        let RemoteJump { resource, back } = jump;
        self.mode = Mode::Table;
        let Some(kind) = self
            .cluster
            .resolve_in_group(&resource.kind, &resource.group)
        else {
            if let Some(pods) = self.cluster.resolve("pods") {
                self.set_root_view(pods);
                self.record_history();
                self.start_watch();
            }
            self.argocd_return = Some(back);
            self.flash_warn(&format!("{context} has no {}; viewing pods", resource.kind));
            return;
        };
        let title = kind.title();
        self.set_root_view(kind);
        if !resource.namespace.is_empty() {
            self.namespace = resource.namespace.clone();
        }
        self.fields = Some(format!("metadata.name={}", resource.name));
        self.scope_label = Some(resource.name.clone());
        self.record_history();
        self.start_watch();
        self.argocd_return = Some(back);
        self.set_flash(format!(
            "Viewing {title}/{} in {context} · esc returns to the Application",
            resource.name
        ));
    }

    /// Whether `⏎` on row `index` goes somewhere, here or in another cluster.
    pub fn argocd_row_jumps(&self, index: usize) -> bool {
        self.argocd_items
            .get(index)
            .is_some_and(|f| f.target.is_some())
            || (matches!(self.argocd_destination, Destination::Context(_))
                && self.managed_row_ordinal(index).is_some())
    }

    /// Why `⏎` did nothing. A remote destination is a different answer from a
    /// line that never named a resource.
    fn no_jump_reason(&self) -> String {
        match &self.argocd_destination {
            Destination::Context(ctx) => {
                format!("these resources live in {ctx}; ⏎ on a managed resource opens it there")
            }
            Destination::Unresolved(server) if !server.is_empty() => {
                format!("these resources live in {server}, which no kubeconfig context serves")
            }
            _ => "no resource to jump to on this line".to_string(),
        }
    }
}

/// Fetch the Application a managed object's tracking metadata named.
///
/// Usually only a name is known, since Argo records the namespace only for
/// Applications outside its own. A cluster can hold thousands of Applications,
/// each several KiB, so the search is a `metadata.name` field selector rather
/// than a full list.
///
/// `Ok(None)` means it genuinely is not there; a read failure stays an error so
/// a denied read never renders as "not found". `subject` breaks ties between
/// same-named Applications in different Argo instances.
async fn fetch_application(
    client: &Client,
    ar: &ApiResource,
    owner: &crate::argocd::OwnerRef,
    subject: (&str, &str, &str, &str),
) -> Result<Option<DynamicObject>, String> {
    if let Some(ns) = &owner.namespace {
        let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), ns, ar);
        return match api.get(&owner.name).await {
            Ok(o) => Ok(Some(o)),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(None),
            Err(e) => Err(format!("reading Application {}: {e}", owner.name)),
        };
    }
    let api: Api<DynamicObject> = Api::all_with(client.clone(), ar);
    let params = ListParams::default().fields(&format!("metadata.name={}", owner.name));
    let mut items = match api.list(&params).await {
        Ok(list) => list.items,
        Err(e) => return Err(format!("looking up Application {}: {e}", owner.name)),
    };
    let (kind, group, namespace, name) = subject;
    if let Some(i) = items
        .iter()
        .position(|a| crate::argocd::manages(a, kind, group, namespace, name))
    {
        return Ok(Some(items.swap_remove(i)));
    }
    // Nothing claims the object. An exact annotation is Argo's own word that
    // this Application owns it, so trust it over a possibly stale status. A bare
    // instance label is not evidence, since Helm writes it too.
    if owner.exact {
        return Ok(items.into_iter().next());
    }
    // A label value stops at 63 characters, so a name of exactly that length may
    // be a truncated prefix and the exact-name selector above would never match.
    if owner.name.len() == LABEL_VALUE_MAX {
        return claimed_by_prefix(client, ar, &owner.name, subject).await;
    }
    Ok(None)
}

/// The Application whose name starts with `prefix` and that claims the subject.
///
/// Only for the truncated-label case, so it pages and stops at the first match
/// rather than materialising a collection that runs to thousands of objects.
async fn claimed_by_prefix(
    client: &Client,
    ar: &ApiResource,
    prefix: &str,
    subject: (&str, &str, &str, &str),
) -> Result<Option<DynamicObject>, String> {
    let (kind, group, namespace, name) = subject;
    let api: Api<DynamicObject> = Api::all_with(client.clone(), ar);
    let mut token: Option<String> = None;
    for _ in 0..PREFIX_SCAN_PAGES {
        let mut params = ListParams::default().limit(PREFIX_SCAN_PAGE);
        if let Some(t) = &token {
            params = params.continue_token(t);
        }
        let page = match api.list(&params).await {
            Ok(page) => page,
            Err(e) => return Err(format!("looking up Application {prefix}…: {e}")),
        };
        if let Some(found) = page.items.into_iter().find(|a| {
            a.metadata
                .name
                .as_deref()
                .is_some_and(|n| n.starts_with(prefix))
                && crate::argocd::manages(a, kind, group, namespace, name)
        }) {
            return Ok(Some(found));
        }
        token = page.metadata.continue_.filter(|t| !t.is_empty());
        if token.is_none() {
            return Ok(None);
        }
    }
    // Ran out of pages with more to read. Saying "not managed by Argo CD" here
    // would report giving up as an answer.
    Err(format!(
        "looking up Application {prefix}…: more than {} pages",
        PREFIX_SCAN_PAGES
    ))
}

/// Normalize a cluster URL for comparison, stripping a scheme's default port
/// (`:443` on `https://`, `:80` on `http://`) in addition to trailing slashes
/// and letter case.
pub(super) fn canonical_server_url(server: &str) -> String {
    let normalized = crate::k8s::normalize_server(server);
    for (scheme, default_port) in [("https://", ":443"), ("http://", ":80")] {
        if let Some(rest) = normalized.strip_prefix(scheme) {
            let (authority, path) = match rest.find('/') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, ""),
            };
            if let Some(host) = authority.strip_suffix(default_port)
                && !host.is_empty()
            {
                return format!("{scheme}{host}{path}");
            }
            break;
        }
    }
    normalized
}

/// Match `spec.destination` against the connected cluster, then the kubeconfig.
fn resolve_destination(
    app: &DynamicObject,
    current_server: &str,
    contexts: &crate::k8s::ContextIndex,
) -> Destination {
    let (server, name) = argocd::destination_ref(app);
    classify_destination(
        server,
        name,
        current_server,
        |c| contexts.server_by_context.get(c).cloned(),
        |s| {
            let want = canonical_server_url(s);
            contexts.by_server.get(&want).cloned().or_else(|| {
                contexts
                    .clusters
                    .iter()
                    .find(|(ctx, _)| {
                        contexts
                            .server_by_context
                            .get(ctx)
                            .is_some_and(|srv| canonical_server_url(srv) == want)
                    })
                    .map(|(ctx, _)| ctx.clone())
            })
        },
        |n| argocd::context_for_name(n, &contexts.clusters),
    )
}

/// The destination decision, with the kubeconfig lookups injected so it can be
/// tested without one.
pub(super) fn classify_destination(
    server: &str,
    name: &str,
    current_server: &str,
    server_for_context: impl Fn(&str) -> Option<String>,
    context_for_server: impl Fn(&str) -> Option<String>,
    context_for_name: impl Fn(&str) -> Option<String>,
) -> Destination {
    // Local means the same server, not the same context name.
    let here = canonical_server_url(current_server);
    let resolved = |ctx: String| {
        if server_for_context(&ctx).is_some_and(|s| canonical_server_url(&s) == here) {
            Destination::Current
        } else {
            Destination::Context(ctx)
        }
    };
    if !server.is_empty() {
        let normalized = canonical_server_url(server);
        // Argo writes the in-cluster destination as the Kubernetes service
        // URL (short or FQDN), with or without the implicit `:443` port.
        let in_cluster = matches!(
            normalized.as_str(),
            "https://kubernetes.default.svc" | "https://kubernetes.default.svc.cluster.local"
        );
        if in_cluster || normalized == here {
            return Destination::Current;
        }
        return match context_for_server(server) {
            Some(ctx) => resolved(ctx),
            None => Destination::Unresolved(server.to_string()),
        };
    }

    if name.is_empty() {
        return Destination::Unresolved(String::new());
    }
    // Try the kubeconfig first. A context of that name is concrete, and taking
    // it over the `in-cluster` convention stops a cluster registered under that
    // name from passing as the local one.
    if let Some(ctx) = context_for_name(name) {
        return resolved(ctx);
    }
    if name == "in-cluster" {
        return Destination::Current;
    }
    Destination::Unresolved(name.to_string())
}

/// Child kinds per parent plural, resolved up front because the spawned gather
/// has no cluster registry. Comes from `adjacent`, so `[views."…"].children`
/// applies here too.
type ChildPlan = HashMap<String, Vec<crate::k8s::Kind>>;

/// Two levels covers Deployment to ReplicaSet to Pod and CronJob to Job to Pod.
/// Kubernetes workloads do not nest deeper.
const MAX_DEPTH: u8 = 2;

/// One object found by walking `ownerReferences` down from a managed resource.
struct Descendant {
    obj: DynamicObject,
    kind: String,
    plural: String,
    depth: u8,
}

fn is_argocd_resource_heading(text: &str) -> bool {
    text.starts_with("Managed resources") || text.starts_with("Applications (")
}

/// Read the live `Application` objects for listed child Applications in this
/// cluster so their rows show `Syncing` and their own sync/health state. Any
/// unreadable child falls back to the parent's `status.resources[]` entry.
/// Returns `true` when at least one child has an operation in flight.
async fn enrich_child_applications(
    client: &Client,
    app_ar: &ApiResource,
    resources: &mut [argocd::ManagedResource],
) -> bool {
    let indices: Vec<(usize, String, String)> = resources
        .iter()
        .take(argocd::MAX_LISTED)
        .enumerate()
        .filter(|(_, r)| {
            r.group == ARGOCD_GROUP && r.kind == "Application" && !r.namespace.is_empty()
        })
        .map(|(i, r)| (i, r.namespace.clone(), r.name.clone()))
        .collect();
    if indices.is_empty() {
        return false;
    }
    let results: Vec<(usize, Option<argocd::ChildAppState>)> = stream::iter(indices)
        .map(|(i, ns, name)| {
            let client = client.clone();
            async move {
                let api: Api<DynamicObject> = Api::namespaced_with(client, &ns, app_ar);
                let state = api
                    .get(&name)
                    .await
                    .ok()
                    .map(|obj| argocd::ChildAppState::from_app(&obj));
                (i, state)
            }
        })
        .buffer_unordered(8)
        .collect()
        .await;
    let mut syncing = false;
    for (i, state) in results {
        if let Some(state) = state {
            syncing |= state.syncing;
            resources[i].child_state = Some(state);
        }
    }
    syncing
}

impl App {
    /// A managed-resource row's identity, stable across re-gathers.
    /// Which entry of `status.resources[]` the row at `index` is, by position
    /// in the managed-resource block (or the ApplicationSet `Applications` block).
    ///
    /// Position rather than name: two managed resources can share a kind,
    /// namespace and name when their API groups differ, so no string built from
    /// the row identifies it.
    pub(super) fn managed_row_ordinal(&self, index: usize) -> Option<usize> {
        let item = self.argocd_items.get(index)?;
        if item.indent != 1 {
            return None;
        }
        let heading = self.argocd_items[..index]
            .iter()
            .rposition(|f| f.level == Level::Heading)?;
        if !is_argocd_resource_heading(&self.argocd_items[heading].text) {
            return None;
        }
        let ordinal = self.argocd_items[heading + 1..index]
            .iter()
            .filter(|f| f.indent == 1)
            .count();
        // "none reported" and "… and N more" are indent-1 rows naming nothing.
        (ordinal < argocd::MAX_LISTED && ordinal < self.argocd_resources.len()).then_some(ordinal)
    }

    /// The row showing the `ordinal`th managed resource, if it is still there.
    pub(super) fn managed_row_at(&self, ordinal: usize) -> Option<usize> {
        let heading = self
            .argocd_items
            .iter()
            .position(|f| f.level == Level::Heading && is_argocd_resource_heading(&f.text))?;
        self.argocd_items[heading + 1..]
            .iter()
            .enumerate()
            .filter(|(_, f)| f.indent == 1)
            .nth(ordinal)
            .map(|(offset, _)| heading + 1 + offset)
    }

    /// `c` in the Argo CD view: show or hide the selected resource's
    /// `ownerReferences` descendants.
    pub(super) fn toggle_argocd_children(&mut self) {
        let Some(index) = self.argocd_state.selected() else {
            return;
        };
        let Some(finding) = self.argocd_items.get(index) else {
            return;
        };
        // Only a row naming a resource in this cluster can be walked; remote
        // destinations and headings carry no target.
        if finding.target.is_none() {
            self.flash_warn(&self.no_jump_reason());
            return;
        }
        let Some(ordinal) = self.managed_row_ordinal(index) else {
            self.flash_warn("expand a managed resource, not one of its children");
            return;
        };
        if self.argocd_expanded.remove(&ordinal).is_some() {
            self.collapse_argocd_children(index);
            return;
        }
        self.spawn_argocd_children(index, ordinal);
    }

    /// Drop the run of deeper-indented findings that follows `index`.
    fn collapse_argocd_children(&mut self, index: usize) {
        let base = self.argocd_items[index].indent;
        let end = self.argocd_items[index + 1..]
            .iter()
            .position(|f| f.indent <= base)
            .map(|n| index + 1 + n)
            .unwrap_or(self.argocd_items.len());
        self.argocd_items.drain(index + 1..end);
    }

    fn spawn_argocd_children(&mut self, index: usize, ordinal: usize) {
        let Some(target) = self.argocd_items[index].target.clone() else {
            return;
        };
        let namespace = target.namespace.clone().unwrap_or_default();
        if namespace.is_empty() {
            self.flash_warn("cluster-scoped resources have no owned workloads to show");
            return;
        }
        // Resolve in the resource's own group. A plural on its own is
        // ambiguous (`services` is core and `serving.knative.dev`), and reading
        // the wrong object would build a tree for something else entirely.
        // The row's own entry, so a kind that collides with another group's
        // resolves to the object this row actually names.
        let Some(parent) = self
            .argocd_resources
            .get(ordinal)
            .and_then(|r| self.cluster.resolve_in_group(&r.kind, &r.group))
        else {
            self.flash_warn("this row's kind is not known to the cluster");
            return;
        };
        let parent_plural = parent.ar.plural.to_lowercase();
        let plan = self.children_plan(&parent, &namespace);

        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let claim = self.claim_status(format!("Argo CD: children of {}…", target.name));
        // Claims are per request, not per view: two rows can be gathering at
        // once and each clears its own when it lands.
        self.argocd_children_claims.push(claim);
        // The counter identifies a request, it does not cancel other rows. Rows
        // expand independently, so the guard is per key: a result is taken only
        // if its row still expects that exact request.
        self.argocd_children_request = self.argocd_children_request.wrapping_add(1);
        let request = self.argocd_children_request;
        self.argocd_expanded.insert(ordinal, request);
        let name = target.name.clone();
        tokio::spawn(async move {
            let findings =
                gather_children(&client, parent, parent_plural, &namespace, &name, &plan).await;
            let _ = tx
                .send(Msg::ArgocdChildren {
                    generation: genr,
                    request,
                    claim,
                    ordinal,
                    findings,
                })
                .await;
        });
    }

    /// Child kinds for the parent and for everything it can own, down to
    /// [`MAX_DEPTH`]. Resolved here because the spawned gather has no registry.
    fn children_plan(&self, parent: &crate::k8s::Kind, namespace: &str) -> ChildPlan {
        let mut plan = ChildPlan::new();
        let mut queue = vec![parent.clone()];
        for _ in 0..MAX_DEPTH {
            let mut next = Vec::new();
            for kind in queue.drain(..) {
                let plural = kind.ar.plural.to_lowercase();
                if plan.contains_key(&plural) {
                    continue;
                }
                let kids: Vec<crate::k8s::Kind> =
                    crate::adjacent::children_for(&self.user_views, &kind.ar, Some(namespace))
                        .iter()
                        .filter_map(|p| self.cluster.resolve(p))
                        .collect();
                next.extend(kids.iter().cloned());
                plan.insert(plural, kids);
            }
            queue = next;
        }
        plan
    }

    /// Insert descendants under the row that asked, if it is still expanded.
    pub(super) fn apply_argocd_children(
        &mut self,
        ordinal: usize,
        request: u64,
        findings: Vec<Finding>,
    ) {
        // Only the request this row is currently waiting on: a collapse or a
        // second expansion of the same row supersedes an earlier result.
        if self.argocd_expanded.get(&ordinal) != Some(&request) {
            return;
        }
        let Some(index) = self.managed_row_at(ordinal) else {
            self.argocd_expanded.remove(&ordinal);
            return;
        };
        let before = self.argocd_items.len();
        self.collapse_argocd_children(index);
        for (offset, finding) in findings.into_iter().enumerate() {
            self.argocd_items.insert(index + 1 + offset, finding);
        }
        // Rows landing above the cursor would otherwise slide the selection onto
        // a different line, which matters because these arrive while the user is
        // still moving around.
        let shift = self.argocd_items.len() as isize - before as isize;
        if let Some(selected) = self.argocd_state.selected()
            && selected > index
            && shift != 0
        {
            let moved = (selected as isize + shift).max(index as isize + 1) as usize;
            self.argocd_state
                .select(Some(moved.min(self.argocd_items.len().saturating_sub(1))));
        }
    }
}

/// Walk `ownerReferences` down from one managed resource.
///
/// Child kinds come from `adjacent`, which already knows Deployment to
/// ReplicaSet to Pod and honours `[views."…"].children`. Each kind is listed
/// once per namespace and reused at every depth.
async fn gather_children(
    client: &Client,
    parent: crate::k8s::Kind,
    parent_plural: String,
    namespace: &str,
    name: &str,
    plan: &ChildPlan,
) -> Vec<Finding> {
    let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), namespace, &parent.ar);
    let root = match api.get(name).await {
        Ok(o) => o,
        Err(e) => {
            return vec![child_finding_text(
                2,
                Level::Warn,
                format!("reading {name}: {e}"),
            )];
        }
    };
    let Some(root_uid) = root.metadata.uid.clone() else {
        return Vec::new();
    };

    let mut lists: HashMap<(String, String), Vec<DynamicObject>> = HashMap::new();
    let mut warn = None;
    let mut found = Vec::new();
    walk(
        client,
        namespace,
        &parent_plural,
        &root_uid,
        1,
        plan,
        &mut lists,
        &mut warn,
        &mut found,
    )
    .await;

    let mut out: Vec<Finding> = found
        .iter()
        .map(|d| child_finding(&d.obj, &d.kind, &d.plural, namespace, d.depth))
        .collect();
    if let Some(w) = warn {
        out.insert(0, child_finding_text(2, Level::Warn, w));
    } else if out.is_empty() {
        out.push(child_finding_text(2, Level::Info, "owns nothing"));
    }
    out
}

/// One level of the walk, depth first so each child is followed by its own.
#[allow(clippy::too_many_arguments)]
fn walk<'a>(
    client: &'a Client,
    namespace: &'a str,
    parent_plural: &'a str,
    parent_uid: &'a str,
    depth: u8,
    plan: &'a ChildPlan,
    // Listings already fetched, keyed by namespace and plural so one cache can
    // serve parents in different namespaces.
    lists: &'a mut HashMap<(String, String), Vec<DynamicObject>>,
    warn: &'a mut Option<String>,
    out: &'a mut Vec<Descendant>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_DEPTH {
            return;
        }
        let Some(kinds) = plan.get(parent_plural) else {
            return;
        };
        for kind in kinds {
            let plural = kind.ar.plural.to_lowercase();
            let key = (namespace.to_string(), plural.clone());
            if !lists.contains_key(&key) {
                let api: Api<DynamicObject> =
                    Api::namespaced_with(client.clone(), namespace, &kind.ar);
                // A failed listing is reported, not swallowed: an empty tree
                // and an unreadable one must not look the same.
                let items = match api.list(&ListParams::default()).await {
                    Ok(list) => list.items,
                    Err(e) => {
                        warn.get_or_insert(format!("listing {plural}: {e}"));
                        Vec::new()
                    }
                };
                lists.insert(key.clone(), items);
            }
            let owned: Vec<DynamicObject> = lists[&key]
                .iter()
                .filter(|o| crate::adjacent::owned_by(o, Some(parent_uid)))
                .cloned()
                .collect();
            for obj in owned {
                let uid = obj.metadata.uid.clone().unwrap_or_default();
                let at = out.len();
                out.push(Descendant {
                    kind: kind.ar.kind.clone(),
                    plural: plural.clone(),
                    obj,
                    depth,
                });
                walk(
                    client,
                    namespace,
                    &plural,
                    &uid,
                    depth + 1,
                    plan,
                    lists,
                    warn,
                    out,
                )
                .await;
                // `revisionHistoryLimit` keeps ten superseded ReplicaSets by
                // default. One scaled to zero that owns no pod is history, and
                // listing it buries the revision actually running. Narrow to
                // ReplicaSets: a Job with no pods yet is still worth showing.
                if out.len() == at + 1
                    && kind.ar.kind == "ReplicaSet"
                    && argocd::scaled_to_zero(&out[at].obj)
                {
                    out.remove(at);
                }
            }
        }
    })
}

/// One descendant row, indented under its parent and independently navigable.
fn child_finding(
    obj: &DynamicObject,
    kind: &str,
    plural: &str,
    namespace: &str,
    depth: u8,
) -> Finding {
    let name = obj.metadata.name.clone().unwrap_or_default();
    let state = argocd::descendant_state(obj);
    let text = if state.is_empty() {
        format!("{kind}/{name}")
    } else {
        format!("{kind}/{name}: {state}")
    };
    let level = match state.as_ref() {
        "Running" | "Succeeded" | "Complete" => Level::Good,
        // The states `theme::status_color` paints yellow: on their way up, not
        // broken. A pod that is still creating is not a blocker.
        "Pending" | "ContainerCreating" | "PodInitializing" | "SchedulingGated" | "Completing"
        | "Progressing" => Level::Warn,
        "" => Level::Info,
        s if s.ends_with(" ready") => Level::Info,
        // Failed, Unknown, and the waiting reasons that mean something is wrong
        // (CrashLoopBackOff, ImagePullBackOff, …).
        _ => Level::Critical,
    };
    child_finding_text(depth + 1, level, text).with_target(Target {
        plural: plural.to_string(),
        namespace: Some(namespace.to_string()),
        name,
    })
}

fn child_finding_text(indent: u8, level: Level, text: impl Into<String>) -> Finding {
    Finding {
        indent,
        level,
        text: text.into(),
        target: None,
    }
}

/// How many causes to name before stopping.
const MAX_CAUSES: usize = 5;

impl App {
    /// Search the cluster for what is making an Application unhealthy when its
    /// own status does not say.
    ///
    /// Only worth doing when [`argocd::health_unexplained`] holds, which with
    /// Argo CD's default `controller.resource.health.persist` is every unhealthy
    /// Application: `status.resources[]` carries no health at all, so the only
    /// place the reason exists is the objects themselves.
    pub(super) fn spawn_argocd_cause(&mut self) {
        // Objects of another cluster are not here, and a plural resolved against
        // this one would open something else of the same name.
        if self.argocd_destination != Destination::Current {
            return;
        }
        // Only resources that can own something, so a ConfigMap costs nothing.
        // Each keeps its own namespace: one Application can span several, and a
        // parent fetched from the wrong one is either missing or somebody else's.
        let parents: Vec<(crate::k8s::Kind, String, String, ChildPlan)> = self
            .argocd_resources
            .iter()
            .filter(|r| !r.namespace.is_empty())
            .filter_map(|r| {
                let kind = self.cluster.resolve_in_group(&r.kind, &r.group)?;
                let plan = self.children_plan(&kind, &r.namespace);
                let plural = kind.ar.plural.to_lowercase();
                plan.get(&plural)
                    .is_some_and(|kids| !kids.is_empty())
                    .then(|| (kind, r.namespace.clone(), r.name.clone(), plan))
            })
            .collect();
        if parents.is_empty() {
            return;
        }

        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let request = self.argocd_request;
        let claim = self.claim_status("Argo CD: looking for the cause…".to_string());
        self.argocd_cause_claim = Some(claim);
        tokio::spawn(async move {
            let mut findings = Vec::new();
            // Shared across parents: several workloads in one namespace would
            // otherwise re-list that namespace's pods once each.
            let mut lists: HashMap<(String, String), Vec<DynamicObject>> = HashMap::new();
            for (kind, namespace, name, plan) in parents {
                if findings.len() >= MAX_CAUSES {
                    break;
                }
                let plural = kind.ar.plural.to_lowercase();
                findings.extend(
                    unhealthy_descendants(
                        &client, kind, plural, &namespace, &name, &plan, &mut lists,
                    )
                    .await,
                );
            }
            findings.truncate(MAX_CAUSES);
            let _ = tx
                .send(Msg::ArgocdCause {
                    generation: genr,
                    request,
                    claim,
                    findings,
                })
                .await;
        });
    }

    /// Put the causes under the line that said none were known.
    pub(super) fn apply_argocd_cause(&mut self, findings: Vec<Finding>) {
        self.argocd_cause_claim = None;
        self.argocd_causes = Some(findings.clone());
        let Some(at) = self.insert_argocd_causes(findings) else {
            return;
        };
        // Drift lines sit below this point, so a cursor parked on one would
        // otherwise slide onto a different row when the search lands.
        let shift = self.argocd_causes.as_ref().map_or(0, Vec::len) as isize;
        if let Some(selected) = self.argocd_state.selected()
            && selected > at
            && shift != 0
        {
            let moved = (selected as isize + shift).max(at as isize + 1) as usize;
            self.argocd_state
                .select(Some(moved.min(self.argocd_items.len().saturating_sub(1))));
        }
    }

    /// Put cause findings under the line that said none was known. Returns
    /// that line's index, or `None` when nothing was inserted.
    fn insert_argocd_causes(&mut self, findings: Vec<Finding>) -> Option<usize> {
        if findings.is_empty() {
            return None;
        }
        let at = self
            .argocd_items
            .iter()
            .position(|f| f.text.contains("but no managed resource reports it"))?;
        for (offset, finding) in findings.into_iter().enumerate() {
            self.argocd_items.insert(at + 1 + offset, finding);
        }
        Some(at)
    }

    /// Show a gathered report. A quiet one, read while a sync runs, keeps the
    /// cursor on its row and the causes already found, and leaves the view as
    /// it was when the read failed or the user expanded a row meanwhile.
    pub(super) fn apply_argocd_report(&mut self, report: ArgocdReport) {
        let ArgocdReport {
            claim,
            title,
            source,
            subject,
            destination,
            findings,
            resources,
            following,
        } = report;
        self.argocd_claim = None;
        self.argocd_pending = false;
        self.argocd_gathered_at = Some(std::time::Instant::now());
        let quiet = claim.is_none();
        if quiet && source.is_none() {
            // Keep following: one failed read says nothing about the sync.
            if let Some(error) = findings.first() {
                self.flash_warn(&error.text);
            }
            return;
        }
        if quiet && !self.argocd_expanded.is_empty() {
            return;
        }
        let previous_managed = self
            .argocd_state
            .selected()
            .and_then(|i| self.managed_row_ordinal(i))
            .and_then(|ordinal| self.argocd_resources.get(ordinal))
            .map(argocd::ManagedResource::resource_ref);
        let previous = self
            .argocd_state
            .selected()
            .and_then(|i| Some((i, row_identity(&self.argocd_items, i)?)));
        self.argocd_following = following;
        self.argocd_resources = resources;
        self.argocd_marked.retain(|marked| {
            self.argocd_resources
                .iter()
                .take(argocd::MAX_LISTED)
                .any(|r| r.resource_ref() == *marked)
        });
        if let Some(source) = source {
            self.argocd_source = Some(*source);
        }
        self.argocd_subject = subject;
        self.argocd_items = findings;
        self.argocd_title = title;
        self.argocd_destination = destination;

        // Nothing in the Application's own status says why it is unhealthy,
        // so go and look. Costs nothing for the rest. A running sync is
        // re-read every few seconds, and searching each time would make the
        // cause rows come and go, so those reads reuse what was found.
        let unexplained = self
            .argocd_source
            .as_ref()
            .is_some_and(|a| argocd::health_unexplained(a, &self.argocd_resources));
        let mut search = false;
        if !unexplained {
            self.argocd_causes = None;
        } else if let Some(causes) = self.argocd_causes.clone().filter(|_| quiet && following) {
            self.insert_argocd_causes(causes);
        } else {
            search = true;
        }

        let first = self
            .argocd_items
            .iter()
            .position(|f| f.target.is_some())
            .unwrap_or(0);
        let selected = match previous.filter(|_| quiet) {
            Some((index, identity)) => {
                // Keep managed rows pinned by ResourceRef even when status text
                // changes or a Sync operation section appears above them (e.g.
                // on a remote destination where findings carry no Target).
                let managed_match = previous_managed.and_then(|ref_id| {
                    self.argocd_resources
                        .iter()
                        .take(argocd::MAX_LISTED)
                        .position(|r| r.resource_ref() == ref_id)
                        .and_then(|ordinal| self.managed_row_at(ordinal))
                });
                // The same object can be listed twice, failed in the sync and
                // again as a managed resource, so its section is matched too.
                let found = |section: bool| {
                    (0..self.argocd_items.len()).find(|&i| {
                        row_identity(&self.argocd_items, i).is_some_and(|other| {
                            other.row == identity.row
                                && (!section || other.section == identity.section)
                        })
                    })
                };
                managed_match
                    .or_else(|| found(true))
                    .or_else(|| found(false))
                    .unwrap_or(index.min(self.argocd_items.len().saturating_sub(1)))
            }
            None => self
                .argocd_reselect
                .take()
                .and_then(|row| self.managed_row_at(row))
                .unwrap_or(first),
        };
        self.argocd_state
            .select((!self.argocd_items.is_empty()).then_some(selected));
        if let Some(claim) = claim {
            self.clear_claimed_status(claim);
        }
        if search {
            self.spawn_argocd_cause();
        }
    }
}

/// What a row of the Argo CD view shows, for finding it again in a re-read.
struct RowIdentity {
    /// The heading the row sits under, without its count.
    section: String,
    /// The object a row opens, or its text when it opens nothing.
    row: Result<Target, String>,
}

fn row_identity(items: &[Finding], index: usize) -> Option<RowIdentity> {
    let finding = items.get(index)?;
    let section = items[..=index]
        .iter()
        .rfind(|f| f.level == Level::Heading)
        .map_or("", |h| h.text.split(" (").next().unwrap_or_default());
    Some(RowIdentity {
        section: section.to_string(),
        row: finding.target.clone().ok_or_else(|| finding.text.clone()),
    })
}

/// Walk one managed resource and report only the descendants in a bad state.
async fn unhealthy_descendants(
    client: &Client,
    parent: crate::k8s::Kind,
    parent_plural: String,
    namespace: &str,
    name: &str,
    plan: &ChildPlan,
    lists: &mut HashMap<(String, String), Vec<DynamicObject>>,
) -> Vec<Finding> {
    let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), namespace, &parent.ar);
    let Ok(root) = api.get(name).await else {
        return Vec::new();
    };
    let Some(uid) = root.metadata.uid.clone() else {
        return Vec::new();
    };
    let mut warn = None;
    let mut found = Vec::new();
    walk(
        client,
        namespace,
        &parent_plural,
        &uid,
        1,
        plan,
        lists,
        &mut warn,
        &mut found,
    )
    .await;

    found
        .iter()
        .filter_map(|d| {
            let state = argocd::descendant_state(&d.obj);
            // Only states that mean something is wrong. A ReplicaSet's ready
            // count is context, not a cause, and the pod under it says more.
            // `ErrImagePull` is the reason a pod carries before the kubelet
            // starts backing off, so matching only the BackOff form would miss
            // the first minute of every broken image.
            let bad = matches!(
                state.as_ref(),
                "Failed" | "Unknown" | "Pending" | "Evicted" | "OOMKilled"
            ) || state.ends_with("BackOff")
                || state.ends_with("Error")
                || state.starts_with("Err");
            bad.then(|| {
                let name = d.obj.metadata.name.clone().unwrap_or_default();
                child_finding_text(2, Level::Critical, format!("{}/{name}: {state}", d.kind))
                    .with_target(Target {
                        plural: d.plural.clone(),
                        namespace: Some(namespace.to_string()),
                        name,
                    })
            })
        })
        .collect()
}
