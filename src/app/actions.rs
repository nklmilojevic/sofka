use super::*;

/// Interactive-shell entrypoint for `exec`/`debug`: prefer bash when the image
/// ships it, otherwise fall back to sh, in a single `sh -c` invocation.
pub(super) const SHELL_FALLBACK: &str = "command -v bash >/dev/null 2>&1 && exec bash || exec sh";

pub(super) enum ActionPatch {
    Resource(Patch<Value>),
    Scale(Value),
}

impl From<Patch<Value>> for ActionPatch {
    fn from(patch: Patch<Value>) -> Self {
        Self::Resource(patch)
    }
}

impl App {
    // ----- actions -------------------------------------------------------

    pub(super) fn request_delete(&mut self, force: bool) {
        if self.deny_readonly() || self.deny_revision_mutation() {
            return;
        }
        // A Helm release row's underlying object is its storage Secret —
        // deleting that secret directly would corrupt Helm's own bookkeeping.
        // The actual semantic action is `helm uninstall`.
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            self.request_helm_uninstall();
            return;
        }
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let targets = self.action_targets();
        if targets.is_empty() {
            return;
        }
        let action = if force { "force-delete" } else { "delete" };
        let plural = self.kind_plural.clone();
        let Some(level) = self.guard(action, &plural, &targets, ConfirmLevel::Plain) else {
            return;
        };
        let cascade = Cascade::Background;
        let managed = self.recreated_note();
        let label = delete_confirm_label(&plural, &targets, force, cascade, managed.as_deref());
        let name_hint = if targets.len() == 1 {
            targets[0].0.clone()
        } else {
            targets.len().to_string()
        };
        self.begin_guarded(
            ConfirmAction::Delete {
                kind,
                targets,
                force,
                cascade,
                managed,
            },
            label,
            level,
            name_hint,
        );
    }

    /// A short "managed by X — recreated on delete" warning when any object in
    /// the current delete selection is owned by Flux or a controller (so the
    /// user knows deletion won't stick). `None` when nothing is managed.
    fn recreated_note(&self) -> Option<String> {
        let objs = self.action_target_objects();
        let managed: Vec<String> = objs.iter().filter_map(managed_by).collect();
        let (mine, total) = (managed.len(), objs.len());
        let first = managed.into_iter().next()?;
        Some(if total == 1 {
            format!("⚠ managed by {first} — recreated on delete")
        } else {
            format!("⚠ {mine}/{total} managed (e.g. {first}) — recreated on delete")
        })
    }

    /// The objects targeted by a bulk-or-single action (marked rows, else the
    /// selection), as owned clones.
    pub(super) fn action_target_objects(&self) -> Vec<DynamicObject> {
        if self.marked.is_empty() {
            self.selected_ref().cloned().into_iter().collect()
        } else {
            self.rows()
                .into_iter()
                .filter(|o| self.marked.contains(&self.key_of(o)) && self.in_row_focus(o))
                .cloned()
                .collect()
        }
    }

    pub(super) fn spawn_patch_action<F>(
        &self,
        kind: Kind,
        targets: Vec<(String, String)>,
        patch: impl Into<ActionPatch>,
        claim: StatusClaim,
        ok_message: String,
        error_message: F,
    ) where
        F: Fn(&str, &str, kube::Error) -> String + Send + 'static,
    {
        let patch = patch.into();
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let mut errors = Vec::new();
            for (name, ns) in targets {
                let api = kind.api(client.clone(), &ns);
                let result = match &patch {
                    ActionPatch::Resource(patch) => api
                        .patch(&name, &PatchParams::default(), patch)
                        .await
                        .map(|_| ()),
                    ActionPatch::Scale(value) => api
                        .patch_scale(&name, &PatchParams::default(), &Patch::Merge(value))
                        .await
                        .map(|_| ()),
                };
                if let Err(e) = result {
                    errors.push(error_message(&name, &ns, e));
                }
            }
            let err = !errors.is_empty();
            let message = if err { errors.join("; ") } else { ok_message };
            let _ = tx
                .send(Msg::Flash {
                    generation: genr,
                    claim,
                    message,
                    err,
                })
                .await;
        });
    }

    pub(super) fn do_delete(
        &mut self,
        kind: Kind,
        targets: Vec<(String, String)>,
        force: bool,
        cascade: Cascade,
    ) {
        let label = if targets.len() > 1 {
            format!("{} {}", targets.len(), kind.ar.plural)
        } else {
            self.action_label(&targets)
        };
        self.note_action(if force { "force-delete" } else { "delete" }, label);
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let progress = if targets.len() == 1 {
            format!("deleting {}…", targets[0].0)
        } else {
            format!("deleting {} {}…", targets.len(), kind.ar.plural)
        };
        let claim = self.claim_status(progress);
        let done_label = if targets.len() == 1 {
            format!("deleted {}", targets[0].0)
        } else {
            format!("deleted {} {}", targets.len(), kind.ar.plural)
        };
        tokio::spawn(async move {
            let mut dp = DeleteParams {
                propagation_policy: Some(cascade.policy()),
                ..DeleteParams::default()
            };
            if force {
                dp = dp.grace_period(0);
            }
            let mut errors = Vec::new();
            for (name, ns) in targets {
                let api = kind.api(client.clone(), &ns);
                if let Err(e) = api.delete(&name, &dp).await {
                    errors.push(format!("delete {name} failed: {e}"));
                }
            }
            let err = !errors.is_empty();
            let message = if err { errors.join("; ") } else { done_label };
            let _ = tx
                .send(Msg::Flash {
                    generation: genr,
                    claim,
                    message,
                    err,
                })
                .await;
        });
    }

    pub(super) fn request_cordon(&mut self, unschedulable: bool) {
        if self.deny_readonly() {
            return;
        }
        if self.kind_plural != "nodes" {
            self.flash_warn("cordon/uncordon applies to nodes");
            return;
        }
        let targets = self.node_action_targets();
        if targets.is_empty() {
            return;
        }
        self.do_cordon_nodes(targets, unschedulable);
    }

    pub(super) fn do_cordon_nodes(&mut self, targets: Vec<String>, unschedulable: bool) {
        let Some(kind) = self.kind.clone() else {
            return;
        };
        self.note_action(
            if unschedulable { "cordon" } else { "uncordon" },
            node_targets_label(&targets),
        );
        let verb = if unschedulable {
            "cordoning"
        } else {
            "uncordoning"
        };
        let progress = if targets.len() == 1 {
            format!("{verb} {}…", targets[0])
        } else {
            format!("{verb} {} nodes…", targets.len())
        };
        let claim = self.claim_status(progress);
        let verb_done = if unschedulable {
            "cordoned"
        } else {
            "uncordoned"
        };
        let targets_len = targets.len();
        let ok_message = if targets_len == 1 {
            format!("{verb_done} {}", targets[0])
        } else {
            format!("{verb_done} {targets_len} nodes")
        };
        let targets = targets
            .into_iter()
            .map(|name| (name, String::new()))
            .collect();
        self.spawn_patch_action(
            kind,
            targets,
            Patch::Merge(node_unschedulable_patch(unschedulable)),
            claim,
            ok_message,
            move |name, _, e| format!("{verb} {name} failed: {e}"),
        );
    }

    pub(super) fn request_csr_decision(&mut self, approve: bool) {
        if self.deny_readonly() {
            return;
        }
        if self.kind_plural != "certificatesigningrequests" {
            self.flash_warn("approve/deny applies to certificatesigningrequests");
            return;
        }
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let (decided, objs): (Vec<_>, Vec<_>) = self
            .action_target_objects()
            .into_iter()
            .partition(csr_decided);
        let skipped = decided
            .iter()
            .map(|o| o.metadata.name.clone().unwrap_or_default())
            .collect::<Vec<_>>()
            .join(", ");
        if objs.is_empty() {
            if !skipped.is_empty() {
                self.flash_warn(&format!("already decided: {skipped}"));
            }
            return;
        }
        let action = if approve { "approve" } else { "deny" };
        let targets: Vec<_> = objs
            .iter()
            .map(|o| (o.metadata.name.clone().unwrap_or_default(), String::new()))
            .collect();
        let plural = self.kind_plural.clone();
        // CSRs are cluster-scoped and have no namespace to match, so a rule
        // with a `namespaces` filter applies to them instead of never matching.
        let Some(level) = self.guard_scope(action, &plural, &targets, ConfirmLevel::Plain, true)
        else {
            return;
        };
        let mut label = csr_confirm_label(approve, &objs);
        if !skipped.is_empty() {
            label.push_str(&format!("\n\nSkipping already decided: {skipped}"));
        }
        let name_hint = match targets.as_slice() {
            [(name, _)] => name.clone(),
            many => many.len().to_string(),
        };
        let details = label.clone();
        let warning = csr_access_warning(approve, &objs);
        self.begin_guarded(
            ConfirmAction::CsrDecision {
                kind,
                approve,
                objs,
            },
            label,
            level,
            name_hint,
        );
        // The typed prompt replaces the confirm popup, so carry the review
        // text into it. It scrolls to the bottom while typing, so the warning
        // is repeated right above what to type.
        if self.mode == Mode::Prompt {
            let warning = warning.map(|w| format!("{w}\n\n")).unwrap_or_default();
            self.prompt_label = format!("{details}\n\n{warning}{}", self.prompt_label);
        }
    }

    pub(super) fn do_csr_decision(&mut self, kind: Kind, approve: bool, objs: Vec<DynamicObject>) {
        let (verb, done) = if approve {
            ("approving", "approved")
        } else {
            ("denying", "denied")
        };
        let label = match objs.as_slice() {
            [one] => one.metadata.name.clone().unwrap_or_default(),
            many => format!("{} CSRs", many.len()),
        };
        self.note_action(if approve { "approve" } else { "deny" }, label.clone());
        let claim = self.claim_status(format!("{verb} {label}…"));
        let ok_message = format!("{done} {label}");
        let now = k8s_openapi::jiff::Timestamp::now().to_string();
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let api: Api<DynamicObject> = Api::all_with(client, &kind.ar);
            let mut errors = Vec::new();
            for obj in objs {
                let name = obj.metadata.name.clone().unwrap_or_default();
                let body =
                    csr_decision_body(&obj, &kind.ar.api_version, &kind.ar.kind, approve, &now);
                if let Err(e) = api
                    .replace_subresource("approval", &name, &PostParams::default(), &body)
                    .await
                {
                    errors.push(format!("{verb} {name} failed: {e}"));
                }
            }
            let err = !errors.is_empty();
            let message = if err { errors.join("; ") } else { ok_message };
            let _ = tx
                .send(Msg::Flash {
                    generation: genr,
                    claim,
                    message,
                    err,
                })
                .await;
        });
    }

    pub(super) fn request_attach(&mut self) {
        if self.deny_readonly() {
            return;
        }
        if self.kind_plural != "pods" {
            self.flash_warn("attach is only available for pods");
            return;
        }
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let container = default_container(obj);
        let targets = [(name.clone(), ns.clone())];
        let Some(level) = self.guard("shell", "pods", &targets, ConfirmLevel::None) else {
            return;
        };
        let label = match &container {
            Some(c) => format!("Attach to {name}:{c}?"),
            None => format!("Attach to {name}?"),
        };
        self.begin_guarded(
            ConfirmAction::Attach {
                ns,
                name: name.clone(),
                container,
            },
            label,
            level,
            name,
        );
    }

    pub(super) fn attach_into(&mut self, ns: String, pod: String, container: Option<String>) {
        if self.deny_readonly() {
            return;
        }
        self.note_action("attach", format!("{pod} in {ns}"));
        let mut argv = self.kubectl_base();
        argv.extend(["attach".into(), "-it".into(), "-n".into(), ns, pod]);
        if let Some(c) = container {
            argv.extend(["-c".into(), c]);
        }
        self.pending = Some(Suspend::Shell(argv));
    }

    /// Navigate to the node the selected row names (k9s `o`). Which field
    /// holds the name comes from the node-reference table — pods name theirs
    /// in the spec, and `[views."…"].node` says where for any other kind — so
    /// this stays one jump rather than a branch per kind.
    pub(super) fn show_node(&mut self) {
        let Some(pointer) = self.node_pointer() else {
            self.flash_warn("this kind names no node (see views.\"…\".node)");
            return;
        };
        self.show_node_at(&pointer);
    }

    /// The jump itself, for callers that already resolved the pointer (`enter`
    /// does, to decide between this and the detail view).
    pub(super) fn show_node_at(&mut self, pointer: &str) {
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let value = crate::views::extract(obj, pointer);
        let target = format!(
            "{}/{}",
            trim_s(&self.kind_plural),
            obj.metadata.name.clone().unwrap_or_default()
        );
        let node = match value {
            Some(Value::String(name)) if !name.is_empty() => name,
            // Landing on something that isn't a name is a bad pointer, not a
            // row still waiting for a node — say which.
            Some(_) => {
                self.flash_warn(&format!("{pointer} on {target} is not a node name"));
                return;
            }
            None => {
                self.flash_warn(&format!("{target} has no node assigned"));
                return;
            }
        };
        self.goto_node(&node, format!("node of {target}"));
    }

    /// Jump to the selected object's controller/owner (k9s Shift-J).
    pub(super) fn jump_owner(&mut self) {
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let owners = obj
            .metadata
            .owner_references
            .as_ref()
            .filter(|o| !o.is_empty());
        let Some(owner) = owners.and_then(|o| o.first()) else {
            self.flash_warn("no owner reference");
            return;
        };
        let group = owner.api_version.split_once('/').map_or("", |(g, _)| g);
        let Some(kind) = self.cluster.resolve_in_group(&owner.kind, group) else {
            self.flash_warn(&format!("owner kind {} unresolved", owner.kind));
            return;
        };
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let owner_name = owner.name.clone();
        let child_name = obj.metadata.name.clone().unwrap_or_default();
        self.push_frame();
        self.namespace = if kind.namespaced { ns } else { String::new() };
        self.kind_plural = kind.ar.plural.to_lowercase();
        self.kind = Some(kind);
        self.labels = None;
        self.fields = Some(format!("metadata.name={owner_name}"));
        self.owner = None;
        self.scope_label = Some(format!("owner of {child_name}"));
        self.filter.clear();
        self.reset_sort();
        self.table_state.select(Some(0));
        self.start_watch();
    }

    /// Copy the (filtered) log buffer to the clipboard (k9s `c` in logs),
    /// or only the selected lines while a `V` selection is open.
    pub(super) fn copy_logs(&mut self) {
        let selecting = self.logs.selecting();
        let (text, n) = if selecting {
            self.logs.selected_text()
        } else {
            self.logs.shown_text(0..=usize::MAX)
        };
        if n == 0 {
            self.flash_warn("no log lines to copy");
            return;
        }
        if selecting {
            self.end_log_selection();
        }
        self.copy_to_clipboard_async(
            text,
            format!("copied {n} log lines"),
            "no clipboard target found (pbcopy/xclip/wl-copy/OSC 52)",
        );
    }

    /// Save the filtered log buffer to `save_dir` (k9s Ctrl-S).
    pub(super) fn save_logs(&mut self) {
        let text = self.filtered_log_text();
        if text.is_empty() {
            self.flash_warn("no log lines to save");
            return;
        }
        let title = self.logs.view.title.clone();
        self.save_text(text, &title, "log", "logs");
    }

    /// Save the whole open document to `save_dir`, as rendered and ignoring
    /// the search, like [`Self::copy_doc`].
    pub(super) fn save_doc(&mut self) {
        let text = self.doc_text();
        if text.is_empty() {
            self.flash_warn("nothing to save");
            return;
        }
        let ext = if self.mode == Mode::Diff || self.detail.yaml {
            "yaml"
        } else {
            "txt"
        };
        let title = self.detail.title.clone();
        self.save_text(text, &title, ext, "document");
    }

    /// Write `text` off the UI thread to `sofka-<title>-<ts>.<ext>` in
    /// `save_dir`, creating the directory first.
    fn save_text(&mut self, text: String, title: &str, ext: &str, what: &'static str) {
        let claim = self.claim_status(format!("saving {what}…"));
        // Saving is a one-shot file operation, not part of the live log
        // stream. Leaving Logs bumps `log_gen`, but must not drop this result
        // and strand its progress flash.
        let genr = self.generation;
        let tx = self.tx.clone();
        let ts = k8s_openapi::jiff::Timestamp::now().as_second();
        let mut safe = String::new();
        for c in title
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
        {
            // File names are capped at 255 bytes on common filesystems; this
            // leaves room for the prefix, timestamp, suffix, and extension.
            if safe.len() + c.len_utf8() > MAX_SAVE_TITLE_BYTES {
                break;
            }
            safe.push(c);
        }
        let stem = format!("sofka-{safe}-{ts}");
        let ext = ext.to_string();
        let save_dir = self.save_dir.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                write_saved(save_dir.as_deref(), &stem, &ext, &text)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = tx
                .send(Msg::Saved {
                    generation: genr,
                    claim,
                    what,
                    result,
                })
                .await;
        });
    }

    pub(super) fn filtered_log_text(&self) -> String {
        self.logs.shown_text(0..=usize::MAX).0
    }

    /// Copy the current single-document view (YAML/describe/diff/events) to
    /// the clipboard (k9s `c` in those views). Copies the whole document — the
    /// `/` search highlights in place, it doesn't filter, so there is no
    /// "matching subset" to copy. An open `V` selection copies only its lines.
    pub(super) fn copy_doc(&mut self) {
        let selected = self
            .detail
            .selection()
            .map(|selection| selection.range().count());
        let text = if selected.is_some() {
            self.detail.selected_text()
        } else {
            self.doc_text()
        };
        if selected.is_none() && text.is_empty() {
            self.flash_warn("nothing to copy");
            return;
        }
        self.detail.selection = None;
        let n = selected.unwrap_or_else(|| text.lines().count());
        self.copy_to_clipboard_async(
            text,
            format!("copied {n} lines"),
            "no clipboard target found (pbcopy/xclip/wl-copy/OSC 52)",
        );
    }

    pub(super) fn doc_text(&self) -> String {
        self.detail
            .lines
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Copy the selected resource's name to the system clipboard (k9s `c`).
    pub(super) fn copy_name(&mut self) {
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        self.copy_to_clipboard_async(
            name.clone(),
            format!("copied: {name}"),
            "no clipboard target found (pbcopy/xclip/wl-copy/OSC 52)",
        );
    }

    pub(super) fn copy_to_clipboard_async(&mut self, text: String, success: String, failure: &str) {
        let claim = self.claim_status("copying to clipboard…");
        let tx = self.tx.clone();
        let genr = self.generation;
        let failure = failure.to_string();
        tokio::spawn(async move {
            let outcome = tokio::task::spawn_blocking(move || copy_to_clipboard(&text))
                .await
                .unwrap_or_default();
            let _ = tx
                .send(Msg::ClipboardCopied {
                    generation: genr,
                    claim,
                    copied: outcome.copied,
                    osc52: outcome.osc52,
                    success,
                    failure,
                })
                .await;
        });
    }

    /// Previous-container logs for the selected pod (k9s `p` on a pod row).
    pub(super) fn open_previous_logs(&mut self) {
        if self.kind_plural != "pods" {
            self.flash_warn("previous logs are for pods (use the container picker elsewhere)");
            return;
        }
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let container = default_container(obj);
        self.launch_logs(
            LogSource::Single {
                ns,
                pod: name.clone(),
                container,
                previous: true,
            },
            format!("{name} — previous logs"),
        );
    }

    /// Rollout-restart a workload by stamping the template annotation (k9s `r`).
    /// Confirmed (y/n) before running, so an accidental keypress can't restart
    /// a workload — and configurable via `restart` guardrails.
    pub(super) fn request_restart(&mut self) {
        if self.deny_readonly() {
            return;
        }
        let targets = self.action_targets();
        if targets.is_empty() {
            return;
        }
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let plural = self.kind_plural.clone();
        let Some(level) = self.guard("restart", &plural, &targets, ConfirmLevel::Plain) else {
            return;
        };
        let (label, name_hint) = match targets.as_slice() {
            [(name, ns)] => (format!("Restart {name} in {ns}?"), name.clone()),
            many => (
                format!("Restart {} {plural}?", many.len()),
                many.len().to_string(),
            ),
        };
        self.begin_guarded(
            ConfirmAction::Restart { kind, targets },
            label,
            level,
            name_hint,
        );
    }

    /// Apply the restart annotation to each confirmed workload.
    pub(super) fn do_restart(&mut self, kind: Kind, targets: Vec<(String, String)>) {
        let now = k8s_openapi::jiff::Timestamp::now().to_string();
        let label = match targets.as_slice() {
            [(name, ns)] => format!("{name} in {ns}"),
            many => format!("{} {}", many.len(), kind.ar.plural),
        };
        self.note_action("restart", label.clone());
        let claim = self.claim_status(format!("restarting {label}…"));
        let ok_message = format!("restarted {label}");
        self.spawn_patch_action(
            kind,
            targets,
            Patch::Strategic(restart_patch(&now)),
            claim,
            ok_message,
            |name, ns, e| format!("restart {name} in {ns} failed: {e}"),
        );
    }

    /// Open the Set-Image picker for the selected workload/pod (k9s `i`).
    pub(super) fn request_set_image(&mut self) {
        if self.deny_readonly() {
            return;
        }
        if self.flux_helmrelease_kind() {
            self.request_chart_version();
            return;
        }
        let is_pod = self.kind_plural == "pods";
        if !self.action_applies(Action::SetImage) {
            self.flash_warn(
                "set image applies to pods, workload controllers and Flux HelmReleases",
            );
            return;
        }
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let ptr = if is_pod {
            "/spec/containers"
        } else {
            "/spec/template/spec/containers"
        };
        let Some(cs) = obj.data.pointer(ptr).and_then(Value::as_array) else {
            self.flash_warn("no containers found");
            return;
        };
        let mut names = Vec::new();
        let mut images = Vec::new();
        for c in cs {
            names.push(
                c.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string(),
            );
            images.push(
                c.get("image")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
        }
        if names.is_empty() {
            self.flash_warn("no containers found");
            return;
        }
        let target = (
            obj.metadata.namespace.clone().unwrap_or_default(),
            obj.metadata.name.clone().unwrap_or_default(),
            self.kind_plural.clone(),
        );
        self.container_list = names;
        self.image_values = images;
        self.image_target = Some(target);
        self.container_state.select(Some(0));
        self.mode = Mode::SetImage;
    }

    /// `i` on a Flux HelmRelease prompts for `spec.chart.spec.version`. A
    /// release using `spec.chartRef` takes its version from the referenced
    /// source, so there is nothing to set on the HelmRelease itself.
    fn request_chart_version(&mut self) {
        let Some(obj) = self.selected_ref() else {
            return;
        };
        if obj.data.pointer("/spec/chart").is_none() {
            let message = if obj.data.pointer("/spec/chartRef").is_some() {
                "chart version comes from the source in spec.chartRef - set it there"
            } else {
                "no spec.chart found"
            };
            self.flash_warn(message);
            return;
        }
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let name = obj.metadata.name.clone().unwrap_or_default();
        self.prompt_input = obj
            .data
            .pointer("/spec/chart/spec/version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.prompt_label = format!("Chart version for {name}:");
        self.arm_prompt(PromptKind::ChartVersion { ns, name });
        self.mode = Mode::Prompt;
    }

    pub(super) fn do_set_chart_version(&mut self, ns: String, name: String, version: String) {
        let Some(kind) = self.kind.clone() else {
            return;
        };
        self.note_action(
            format!("set chart version {version}"),
            format!("{name} in {ns}"),
        );
        let claim = self.claim_status(format!("setting chart version: {name} → {version}…"));
        let ok_message = format!("chart version set: {name} → {version}");
        self.spawn_patch_action(
            kind,
            vec![(name, ns)],
            Patch::Merge(chart_version_patch(&version)),
            claim,
            ok_message,
            |_, _, e| format!("set chart version failed: {e}"),
        );
    }

    pub(super) fn key_set_image(&mut self, key: KeyInput) {
        let len = self.container_list.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => self.mode = Mode::Table,
            (Some(Action::Down), _) => list_step(&mut self.container_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.container_state, len, false),
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                &mut self.container_state,
                len,
                a.page_size(self.picker_page_items),
                true,
            ),
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                &mut self.container_state,
                len,
                a.page_size(self.picker_page_items),
                false,
            ),
            (Some(Action::Accept), _) => {
                if self.deny_readonly() {
                    return;
                }
                if let Some(i) = self.container_state.selected()
                    && let Some(container) = self.container_list.get(i).cloned()
                    && let Some((ns, name, plural)) = self.image_target.clone()
                {
                    self.prompt_label = format!("New image for {container}:");
                    self.prompt_input = self.image_values.get(i).cloned().unwrap_or_default();
                    self.arm_prompt(PromptKind::SetImage {
                        ns,
                        name,
                        plural,
                        container,
                    });
                    self.mode = Mode::Prompt;
                }
            }
            _ => {}
        }
    }

    pub(super) fn do_set_image(
        &mut self,
        ns: String,
        name: String,
        plural: String,
        container: String,
        image: String,
    ) {
        let Some(kind) = self.kind.clone() else {
            return;
        };
        self.note_action(
            format!("set-image {container}={image}"),
            format!("{name} in {ns}"),
        );
        let claim = self.claim_status(format!("setting image: {container} → {image}…"));
        let ok_message = format!("image set: {container} → {image}");
        self.spawn_patch_action(
            kind,
            vec![(name, ns)],
            Patch::Strategic(set_image_patch(&plural, &container, &image)),
            claim,
            ok_message,
            |_, _, e| format!("set image failed: {e}"),
        );
    }

    pub(super) fn request_edit(&mut self) {
        if self.deny_readonly() || self.deny_revision_mutation() {
            return;
        }
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let obj = obj.clone();
        let resource = self.kubectl_resource();
        let plural = self.kind_plural.clone();
        self.edit_object(resource, &plural, &obj);
    }

    /// `e` in a YAML or describe view edits the object the document shows,
    /// not the table row, which can move while the watch is still filling.
    /// `kubectl edit` goes by name, so the object is read first to make sure
    /// it was not replaced under the same name while the document was open.
    pub(super) fn request_document_edit(&mut self) {
        if !self.document_editable()
            || self.deny_readonly()
            || self.deny_revision_mutation()
            || self.document_edit_task.is_some()
        {
            return;
        }
        let Some(source) = self.document_source.clone() else {
            return;
        };
        self.document_edit_request = self.document_edit_request.wrapping_add(1);
        let request = self.document_edit_request;
        let generation = self.generation;
        let tx = self.tx.clone();
        self.document_edit_task = Some(tokio::spawn(async move {
            let result = source.read().await.map(Box::new);
            let _ = tx
                .send(Msg::DocumentEditRead {
                    generation,
                    request,
                    result,
                })
                .await;
        }));
    }

    /// The identity check for [`Self::request_document_edit`] came back.
    pub(super) fn edit_document_object(&mut self, result: Result<Box<DynamicObject>, String>) {
        if self.mode != Mode::Detail || !self.document_editable() || self.deny_readonly() {
            return;
        }
        let fresh = match result {
            Ok(fresh) => fresh,
            Err(error) => {
                self.flash_warn(&format!("cannot edit: {error}"));
                return;
            }
        };
        let Some(source) = self.document_source.as_ref() else {
            return;
        };
        if matches!(source.view, refresh::RefreshView::DecodedSecret) {
            self.edit_decoded_secret(*fresh);
            return;
        }
        let ar = &source.kind.ar;
        let plural = ar.plural.to_lowercase();
        let resource = if ar.group.is_empty() {
            ar.plural.clone()
        } else {
            format!("{}.{}.{}", ar.plural, ar.version, ar.group)
        };
        self.edit_object(resource, &plural, &fresh);
        if matches!(self.mode, Mode::Confirm | Mode::Prompt) {
            self.confirm_return = Mode::Detail;
        } else if self.pending.is_some() {
            self.reload_after_suspend = true;
        }
    }

    fn edit_object(&mut self, resource: String, plural: &str, obj: &DynamicObject) {
        if self.deny_readonly() {
            return;
        }
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let edit_label = if ns.is_empty() {
            name.clone()
        } else {
            format!("{name} in {ns}")
        };
        // A GitOps- or controller-managed object gets its spec reverted on the
        // next reconcile — warn (and confirm) before opening the editor.
        let managed = managed_by(obj);
        let base = if managed.is_some() {
            ConfirmLevel::Plain
        } else {
            ConfirmLevel::None
        };
        let targets = [(name.clone(), ns.clone())];
        let Some(level) = self.guard("edit", plural, &targets, base) else {
            return;
        };
        let Some(level) = (if plural == "secrets" {
            self.guard("secret-edit", plural, &targets, level)
        } else {
            Some(level)
        }) else {
            return;
        };
        let mut argv = self.kubectl_base();
        argv.push("edit".into());
        if !ns.is_empty() {
            argv.push("-n".into());
            argv.push(ns);
        }
        argv.extend(["--".into(), resource, name.clone()]);
        let warning = managed.map(|owner| {
            format!("⚠ Managed by {owner} — your edit will be reverted on the next reconcile.")
        });
        let label = match &warning {
            Some(warning) => format!("{warning} Edit anyway?"),
            None => format!("Edit {} {edit_label}?", trim_s(plural)),
        };
        self.begin_guarded(
            ConfirmAction::Edit {
                argv,
                label: edit_label,
            },
            label,
            level,
            name,
        );
        if self.mode == Mode::Prompt
            && let Some(warning) = warning
        {
            self.prompt_label = format!("{warning}\n\n{}", self.prompt_label);
        }
    }

    pub(super) fn request_exec(&mut self) {
        if self.deny_readonly() {
            return;
        }
        if self.kind_plural != "pods" {
            self.flash_warn("shell is only available for pods");
            return;
        }
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        self.request_exec_target(ns, name, None);
    }

    pub(super) fn request_exec_target(
        &mut self,
        ns: String,
        name: String,
        container: Option<String>,
    ) {
        if self.deny_readonly() {
            return;
        }
        // Shell is gated by guardrails (deny / confirm) but has no default
        // confirmation, so an unguarded shell opens straight away.
        let targets = [(name.clone(), ns.clone())];
        let Some(level) = self.guard("shell", "pods", &targets, ConfirmLevel::None) else {
            return;
        };
        let label = match &container {
            Some(c) => format!("Shell into {name}:{c}?"),
            None => format!("Shell into {name}?"),
        };
        self.begin_guarded(
            ConfirmAction::Exec {
                ns,
                name: name.clone(),
                container,
            },
            label,
            level,
            name,
        );
    }

    /// Shell into `pod`, optionally pinned to `container` (k9s-style `-c`).
    /// Shared by the plain pod-row shell (`s`) and the per-container picker.
    pub(super) fn exec_into(&mut self, ns: String, pod: String, container: Option<String>) {
        if self.deny_readonly() {
            return;
        }
        let container = container.or_else(|| {
            let obj = self
                .store
                .get(&format!("{ns}/{pod}"))
                .or_else(|| self.store.get(&format!("pods/{ns}/{pod}")))?;
            default_container(obj)
        });
        self.shell_target = Some(ShellTarget {
            ns: ns.clone(),
            pod: pod.clone(),
            container: container.clone(),
        });
        self.note_action("shell", format!("{pod} in {ns}"));
        let mut argv = self.kubectl_base();
        argv.extend(["exec".into(), "-it".into(), "-n".into(), ns, pod]);
        if let Some(c) = container {
            argv.push("-c".into());
            argv.push(c);
        }
        argv.extend(["--".into(), "sh".into(), "-c".into(), SHELL_FALLBACK.into()]);
        self.pending = Some(Suspend::Shell(argv));
    }

    /// `:debug` — attach an ephemeral debug container to the selected pod via
    /// `kubectl debug`, prompting for the image (prefilled with the configured
    /// default). `target` pins `--target=<container>` when launched from the
    /// container picker. Gated by read-only mode and the `debug` guardrail.
    pub(super) fn request_debug(&mut self, target: Option<String>) {
        if self.deny_readonly() {
            return;
        }
        // On a node, `:debug` launches a privileged node debug pod instead of
        // an in-pod ephemeral container.
        if self.kind_plural == "nodes" {
            self.request_node_debug();
            return;
        }
        if self.kind_plural != "pods" {
            self.flash_warn("debug: select a pod (ephemeral container) or node (debug pod)");
            return;
        }
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        self.request_debug_target(ns, name, target, None);
    }

    pub(super) fn request_debug_target(
        &mut self,
        ns: String,
        name: String,
        target: Option<String>,
        recovery: Option<Box<CommandFailure>>,
    ) {
        if self.deny_readonly() {
            return;
        }
        let targets = [(name.clone(), ns.clone())];
        if self
            .guard("debug", "pods", &targets, ConfirmLevel::None)
            .is_none()
        {
            return;
        }
        self.prompt_label = match &target {
            Some(c) => format!("Debug image for {name} (--target {c}, ⏎ to accept):"),
            None => format!("Debug image for {name} (⏎ to accept):"),
        };
        self.prompt_input = self.debug.image.clone();
        self.arm_prompt(PromptKind::Debug {
            ns,
            pod: name,
            target,
            recovery,
        });
        self.mode = Mode::Prompt;
    }

    pub(super) fn confirm_debug(
        &mut self,
        ns: String,
        pod: String,
        target: Option<String>,
        image: String,
        recovery: Option<Box<CommandFailure>>,
    ) {
        if self.deny_readonly() {
            if recovery.is_some() {
                self.retain_recovery_error();
            }
            return;
        }
        let targets = [(pod.clone(), ns.clone())];
        let Some(level) = self.guard("debug", "pods", &targets, ConfirmLevel::None) else {
            if recovery.is_some() {
                self.retain_recovery_error();
            }
            return;
        };
        let label = format!("Start debug container in {ns}/{pod} with image {image}?");
        self.begin_guarded(
            ConfirmAction::Debug {
                ns,
                pod: pod.clone(),
                target,
                image,
                recovery,
            },
            label,
            level,
            pod,
        );
    }

    /// Launch `kubectl debug` for the ephemeral container: suspends the TUI and
    /// shells out interactively, exactly like exec/attach. The ephemeral
    /// container persists on the pod (Kubernetes can't remove it) until the pod
    /// is recreated — so there's nothing for sofka to clean up afterwards.
    pub(super) fn do_debug(
        &mut self,
        ns: String,
        pod: String,
        target: Option<String>,
        image: String,
        recovery: Option<Box<CommandFailure>>,
    ) {
        let tgt = target
            .as_deref()
            .map(|c| format!(" --target {c}"))
            .unwrap_or_default();
        self.note_action(format!("debug ({image}){tgt}"), format!("{pod} in {ns}"));
        let mut argv = self.kubectl_base();
        argv.extend([
            "debug".into(),
            "-it".into(),
            "-n".into(),
            ns,
            pod,
            format!("--image={image}"),
        ]);
        if let Some(c) = target {
            argv.push(format!("--target={c}"));
        }
        if let Some(p) = &self.debug.profile {
            argv.push(format!("--profile={p}"));
        }
        // No configured command = an interactive shell (bash if the image has
        // it, else sh), mirroring the pod shell; otherwise the configured argv.
        if self.debug.command.is_empty() {
            argv.extend(["--".into(), "sh".into(), "-c".into(), SHELL_FALLBACK.into()]);
        } else {
            argv.push("--".into());
            argv.extend(self.debug.command.clone());
        }
        self.pending = Some(match recovery {
            Some(failure) => Suspend::Recovery { argv, failure },
            None => Suspend::Shell(argv),
        });
    }

    /// `:debug` on a node — preview and confirm the host access a node debug
    /// pod grants, then launch it. A node debugger is privileged by design
    /// (host filesystem at `/host`, host PID/network/IPC), so this always
    /// confirms, on top of any `node-debug` guardrail.
    pub(super) fn request_node_debug(&mut self) {
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let node = obj.metadata.name.clone().unwrap_or_default();
        let targets = [(node.clone(), String::new())];
        let Some(level) = self.guard("node-debug", "nodes", &targets, ConfirmLevel::Plain) else {
            return;
        };
        let image = self.debug.node_image.clone();
        let namespace = self.debug.node_namespace.clone();
        let profile = self.debug.node_profile.clone();
        let profile_note = profile
            .as_deref()
            .map(|p| format!(", profile {p}"))
            .unwrap_or_default();
        let label = format!(
            "⚠ Node debug pod on {node} (image {image} in {namespace}{profile_note}) — \
             grants the host filesystem (/host) and host PID/network/IPC namespaces. Launch?"
        );
        self.begin_guarded(
            ConfirmAction::NodeDebug {
                node: node.clone(),
                image,
                namespace,
                profile,
            },
            label,
            level,
            node,
        );
    }

    /// Launch `kubectl debug node/<node>` and suspend into it, pinning a unique
    /// `-c` container name so `:debug-clean` deletes only debugger pods sofka
    /// itself created (kubectl leaves them running after the session).
    pub(super) fn do_node_debug(
        &mut self,
        node: String,
        image: String,
        namespace: String,
        profile: Option<String>,
    ) {
        self.note_action(format!("node-debug ({image})"), format!("node/{node}"));
        let container = node_debug_container_name();
        let entry = LaunchedNodeDebugger {
            namespace: namespace.clone(),
            node: node.clone(),
            container: container.clone(),
        };
        if !self.launched_node_debuggers.contains(&entry) {
            self.launched_node_debuggers.push(entry);
        }
        let mut argv = self.kubectl_base();
        argv.extend([
            "debug".into(),
            format!("node/{node}"),
            "-it".into(),
            "-n".into(),
            namespace,
            "-c".into(),
            container,
            format!("--image={image}"),
        ]);
        if let Some(p) = profile {
            argv.push(format!("--profile={p}"));
        }
        argv.extend(["--".into(), "sh".into(), "-c".into(), SHELL_FALLBACK.into()]);
        self.pending = Some(Suspend::Shell(argv));
    }

    /// `:debug-clean` — delete the node debugger pods sofka launched this
    /// session, gated by read-only mode and the `delete` guardrail on `pods`.
    /// No-op with a flash when none were launched.
    pub(super) fn request_debug_cleanup(&mut self) {
        if self.deny_readonly() {
            return;
        }
        if self.launched_node_debuggers.is_empty() {
            self.flash_warn("no node debuggers launched this session");
            return;
        }
        let targets: Vec<(String, String)> = self
            .launched_node_debuggers
            .iter()
            .map(|d| (format!("node-debugger-{}", d.node), d.namespace.clone()))
            .collect();
        let Some(level) = self.guard("delete", "pods", &targets, ConfirmLevel::Plain) else {
            return;
        };
        let mut nodes: Vec<&str> = self
            .launched_node_debuggers
            .iter()
            .map(|d| d.node.as_str())
            .collect();
        nodes.sort_unstable();
        nodes.dedup();
        let label = format!(
            "Delete node debugger pod(s) on {} launched this session?",
            nodes.join(", ")
        );
        let hint = if nodes.len() == 1 {
            nodes[0].to_string()
        } else {
            self.launched_node_debuggers.len().to_string()
        };
        self.begin_guarded(ConfirmAction::CleanupDebuggers, label, level, hint);
    }

    /// Delete every `node-debugger-*` pod scheduled on a tracked node, in its
    /// tracked namespace, carrying the unique container name sofka minted for
    /// it. Keeps failed entries tracked so `:debug-clean` can be retried.
    pub(super) fn do_cleanup_debuggers(&mut self) {
        let targets = self.launched_node_debuggers.clone();
        if targets.is_empty() {
            return;
        }
        let mut nodes: Vec<&str> = targets.iter().map(|d| d.node.as_str()).collect();
        nodes.sort_unstable();
        nodes.dedup();
        self.note_action("debug-clean", nodes.join(", "));
        let claim = self.claim_status(format!("cleaning up {} node debugger(s)…", targets.len()));
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let mut deleted = 0usize;
            let mut failed: Vec<String> = Vec::new();
            let mut cleaned: Vec<LaunchedNodeDebugger> = Vec::new();
            for entry in targets {
                let pods: Api<Pod> = Api::namespaced(client.clone(), &entry.namespace);
                let listed = pods
                    .list(&ListParams::default().fields(&format!("spec.nodeName={}", entry.node)))
                    .await;
                let list = match listed {
                    Ok(l) => l,
                    Err(e) => {
                        failed.push(format!(
                            "{} (node {}): list failed: {e}",
                            entry.namespace, entry.node
                        ));
                        continue;
                    }
                };
                let mut entry_failed = false;
                for pod in list.items {
                    let Some(name) = pod.metadata.name.as_deref() else {
                        continue;
                    };
                    if !name.starts_with("node-debugger-") {
                        continue;
                    }
                    let owns_container = pod.spec.as_ref().is_some_and(|spec| {
                        spec.containers.iter().any(|c| c.name == entry.container)
                    });
                    if !owns_container {
                        continue;
                    }
                    match pods.delete(name, &DeleteParams::default()).await {
                        Ok(_) => deleted += 1,
                        Err(kube::Error::Api(status)) if status.code == 404 => {}
                        Err(e) => {
                            entry_failed = true;
                            failed.push(format!("{}/{name}: {e}", entry.namespace));
                        }
                    }
                }
                if !entry_failed {
                    cleaned.push(entry);
                }
            }
            let _ = tx
                .send(Msg::DebuggersCleaned {
                    generation: genr,
                    claim,
                    deleted,
                    failed,
                    cleaned,
                })
                .await;
        });
    }

    pub(super) fn request_scale(&mut self) {
        if self.deny_readonly() || self.deny_revision_mutation() {
            return;
        }
        if !self.kind.as_ref().is_some_and(|kind| kind.scalable) {
            self.flash_warn("resource does not support scale with PATCH");
            return;
        }
        let objs = self.action_target_objects();
        if objs.is_empty() {
            return;
        }
        self.prompt_label = if let [obj] = objs.as_slice() {
            let name = obj.metadata.name.clone().unwrap_or_default();
            let cur = self
                .kind
                .as_ref()
                .filter(|kind| {
                    matches!(kind.ar.group.as_str(), "apps" | "extensions" | "")
                        && matches!(
                            kind.ar.plural.as_str(),
                            "deployments"
                                | "statefulsets"
                                | "replicasets"
                                | "replicationcontrollers"
                        )
                })
                .and_then(|_| obj.data.pointer("/spec/replicas").and_then(Value::as_i64));
            if let Some(cur) = cur {
                format!("Scale {name} to replicas (current {cur}):")
            } else {
                format!("Scale {name} to replicas:")
            }
        } else {
            format!("Scale {} {} to replicas:", objs.len(), self.kind_plural)
        };
        let targets = objs
            .iter()
            .map(|o| {
                (
                    o.metadata.name.clone().unwrap_or_default(),
                    o.metadata.namespace.clone().unwrap_or_default(),
                )
            })
            .collect();
        self.prompt_input.clear();
        self.arm_prompt(PromptKind::Scale { targets });
        self.mode = Mode::Prompt;
    }

    pub(super) fn request_port_forward(&mut self) {
        let Some(obj) = self.selected_ref() else {
            return;
        };
        if !matches!(self.kind_plural.as_str(), "pods" | "services") {
            self.flash_warn("port-forward applies to pods/services");
            return;
        }
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();

        let mut items = match self.kind_plural.as_str() {
            "services" => service_port_labels(&obj.data),
            _ => pod_port_labels(&obj.data),
        };
        items.dedup();
        self.pf_picker_in_use = items
            .iter()
            .map(|item| {
                let ports = item.split_whitespace().next().unwrap_or(item);
                let local = ports.split_once(':').map_or(ports, |(local, _)| local);
                local.parse::<u16>().is_ok_and(|port| {
                    matches!(
                        probe_local_port(&*self.pf_port_binder, port),
                        LocalPort::InUse
                    )
                })
            })
            .collect();
        items.push("Custom…".into());

        self.pf_picker_items = items;
        self.pf_picker_state.select(Some(0));
        self.pf_picker_target = Some((ns, name));
        self.mode = Mode::PortForwardPicker;
    }

    /// Start a native background port-forward over `kube-rs` WebSockets (not a
    /// foreground `Suspend::Shell` — a forward keeps running while you browse).
    /// `config_name` links the forward back to its `[[forwards]]` entry.
    pub(super) fn start_port_forward_named(
        &mut self,
        ns: String,
        target: String,
        ports: String,
        config_name: Option<String>,
    ) -> bool {
        let resolved_ns = if ns.is_empty() {
            if self.cluster.default_namespace.is_empty() {
                "default".to_string()
            } else {
                self.cluster.default_namespace.clone()
            }
        } else {
            ns.clone()
        };
        let tx = self.tx.clone();
        let on_state_change: crate::k8s::portforward::StateNotify =
            std::sync::Arc::new(move || {
                let _ = tx.try_send(Msg::PortForwardUpdate);
            });
        let req = PortForwardRequest {
            client: self.pf_client.subscribe(),
            namespace: resolved_ns,
            target: target.clone(),
            ports: ports.clone(),
            on_state_change: Some(on_state_change),
        };
        match (self.pf_spawner)(req) {
            Ok(handle) => {
                let last_state = handle.state();
                let pf = PortForward {
                    context: self.cluster.context.clone(),
                    cluster_url: self.cluster.cluster_url.clone(),
                    ns,
                    target,
                    ports,
                    config_name,
                    handle,
                    last_state,
                };
                self.flash = format!("port-forwarding {} (:pf to view/stop)", pf.label());
                self.flash_err = false;
                self.port_forwards.push(pf);
                true
            }
            Err(e) => {
                self.flash_warn(&format!("port-forward failed to start: {e}"));
                false
            }
        }
    }

    pub(super) fn local_forward_port_available(&mut self, ports: &str) -> bool {
        let local = ports.split_once(':').map_or(ports, |(local, _)| local);
        let Ok(port) = local.parse::<u16>() else {
            return true;
        };
        if port == 0 {
            return true;
        }
        match probe_local_port(&*self.pf_port_binder, port) {
            LocalPort::Available => true,
            LocalPort::InUse => {
                self.flash_warn(&format!("port {port} is already in use"));
                false
            }
            LocalPort::Unbindable(error) => {
                self.flash_warn(&format!("cannot bind local port {port}: {error}"));
                false
            }
        }
    }

    pub(super) fn start_port_forward(&mut self, ns: String, target: String, ports: String) -> bool {
        self.start_port_forward_named(ns, target, ports, None)
    }

    /// Whether the `[[forwards]]` entry named `name` has a live child.
    pub(super) fn forward_running(&self, name: &str) -> bool {
        self.port_forwards
            .iter()
            .any(|pf| pf.config_name.as_deref() == Some(name))
    }

    /// Whether any live port-forward targets the given `(namespace, name)` on
    /// the current cluster and resource kind. Used by the table renderer to
    /// mark forwarded rows. Matched by both context name and cluster URL so
    /// neither a context name remap nor same-server-different-credentials
    /// causes a false marker. The `kind_plural` distinguishes `svc/web` from
    /// `pod/web` so a forward on a service doesn't mark a pod with the same
    /// name and vice-versa.
    pub fn has_port_forward(&self, ns: &str, name: &str, kind_plural: &str) -> bool {
        let ctx = &self.cluster.context;
        let url = &self.cluster.cluster_url;
        let target = forward_target(kind_plural, name);
        self.port_forwards.iter().any(|pf| {
            pf.context == *ctx
                && pf.cluster_url == *url
                && pf.ns == ns
                && pf.target == target
                && !pf.state().is_error()
        })
    }

    /// Start one saved forward by its config index.
    pub(super) fn start_configured_forward(&mut self, idx: usize) {
        let Some(f) = self.forwards_cfg.get(idx).cloned() else {
            return;
        };
        if self.forward_running(&f.name) {
            self.flash_warn(&format!("forward '{}' is already running", f.name));
            return;
        }
        self.start_port_forward_named(f.namespace, f.target, f.ports, Some(f.name));
    }

    /// Start every `autostart = true` saved forward that applies to the
    /// current context and isn't already running. Called on connect and
    /// after a context switch.
    pub fn start_autostart_forwards(&mut self) {
        if !self.cluster.connected {
            return;
        }
        let context = self.cluster.context.clone();
        for i in 0..self.forwards_cfg.len() {
            let f = &self.forwards_cfg[i];
            if f.autostart
                && f.matches_context(&context)
                && !f.name.is_empty()
                && !self.forward_running(&f.name)
            {
                self.start_configured_forward(i);
            }
        }
    }

    /// Saved forwards with no live child, as `(config index, entry)` — the
    /// "stopped" tail of the `:pf` list.
    pub fn stopped_configured_forwards(&self) -> Vec<(usize, &crate::config::Forward)> {
        self.forwards_cfg
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.name.is_empty() && !self.forward_running(&f.name))
            .collect()
    }

    /// Reconcile live native port-forwards: drop any whose task terminated and
    /// surface reconnect, recovery, or error state transitions in the status
    /// bar. Called on every tick and on `Msg::PortForwardUpdate`.
    pub fn reap_port_forwards(&mut self) {
        use crate::k8s::portforward::ForwardState;

        let mut i = 0;
        while i < self.port_forwards.len() {
            if self.port_forwards[i].handle.is_finished() {
                let pf = self.port_forwards.remove(i);
                match pf.handle.state() {
                    ForwardState::Error(msg) => {
                        let clean = crate::diagnostics::printable(&msg);
                        self.flash_warn(&format!("port-forward {} exited: {clean}", pf.label()));
                    }
                    _ => {
                        self.flash_warn(&format!("port-forward {} exited", pf.label()));
                    }
                }
                continue;
            }
            let state = self.port_forwards[i].handle.state();
            if state != self.port_forwards[i].last_state {
                let prev = std::mem::replace(&mut self.port_forwards[i].last_state, state.clone());
                let label = self.port_forwards[i].label();
                match (&prev, &state) {
                    (ForwardState::Reconnecting { .. }, ForwardState::Active { pod, .. }) => {
                        self.flash = format!("port-forward {label} reconnected ({pod})");
                        self.flash_err = false;
                    }
                    (_, ForwardState::Reconnecting { attempt: 1, reason }) => {
                        let clean = crate::diagnostics::printable(reason);
                        self.flash_warn(&format!("port-forward {label} reconnecting: {clean}"));
                    }
                    (_, ForwardState::Error(reason)) => {
                        let clean = crate::diagnostics::printable(reason);
                        self.flash_warn(&format!("port-forward {label} error: {clean}"));
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        let len = self.port_forwards.len() + self.stopped_configured_forwards().len();
        if let Some(sel) = self.pf_state.selected() {
            self.pf_state.select(if len == 0 {
                None
            } else {
                Some(sel.min(len - 1))
            });
        }
    }

    /// Cleanly stop and drop every active port-forward (used on context switch
    /// and app exit).
    pub fn stop_all_port_forwards(&mut self) {
        for mut pf in self.port_forwards.drain(..) {
            pf.stop();
        }
        let len = self.stopped_configured_forwards().len();
        if self.pf_state.selected().is_some() {
            self.pf_state.select(if len == 0 { None } else { Some(0) });
        }
    }

    /// Cancel active upstream WebSocket streams before job-control suspend
    /// (`Ctrl-Z`) while keeping local listeners bound.
    pub fn suspend_port_forwards(&mut self) {
        for pf in &self.port_forwards {
            pf.handle.suspend();
        }
    }

    /// Wake all running port-forwards after `fg`, sleep wake, or credential
    /// renewal so they re-verify and reconnect immediately.
    pub fn resume_port_forwards(&mut self) {
        for pf in &self.port_forwards {
            pf.handle.resume();
        }
    }

    pub(super) fn open_port_forwards(&mut self) {
        let len = self.port_forwards.len() + self.stopped_configured_forwards().len();
        self.pf_state.select(if len == 0 { None } else { Some(0) });
        self.mode = Mode::PortForwards;
    }

    /// The `:pf` list is the running forwards followed by the saved-but-
    /// stopped `[[forwards]]` entries; `x`/`s` stops a running one, `⏎`/`s`
    /// starts a stopped one.
    pub(super) fn key_port_forwards(&mut self, key: KeyInput) {
        let running = self.port_forwards.len();
        let len = running + self.stopped_configured_forwards().len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => self.mode = Mode::Table,
            (Some(Action::Down), _) => list_step(&mut self.pf_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.pf_state, len, false),
            (Some(Action::Toggle), _) | (Some(Action::Start), _) => {
                let Some(i) = self.pf_state.selected() else {
                    return;
                };
                if i < running {
                    // Enter on a running forward is a no-op, not a stop — a
                    // reflexive ⏎ shouldn't kill a tunnel.
                    if key.action == Some(Action::Toggle) {
                        self.stop_selected_port_forward();
                    }
                } else if let Some(&(idx, _)) = self.stopped_configured_forwards().get(i - running)
                {
                    self.start_configured_forward(idx);
                }
            }
            _ => {}
        }
    }

    pub(super) fn open_skins(&mut self) {
        // An alias such as `latte` names the same built-in palette as its
        // listed full name, so fall back to comparing the palettes.
        let current = self.active_skin.as_deref().and_then(|active| {
            let palette = crate::theme::builtin(&active.trim().to_ascii_lowercase())?;
            self.skin_list
                .iter()
                .position(|name| name == active)
                .or_else(|| {
                    self.skin_list.iter().position(|name| {
                        crate::theme::builtin(&name.to_ascii_lowercase()) == Some(palette)
                    })
                })
        });
        self.skin_state.select(if self.skin_list.is_empty() {
            None
        } else {
            Some(current.unwrap_or(0))
        });
        // Reopening from the palette mid-preview keeps the original origin.
        if self.skin_preview_origin.is_none() {
            self.skin_preview_origin = Some((self.active_skin.clone(), crate::theme::snapshot()));
        }
        self.mode = Mode::Skins;
    }

    pub(super) fn key_skins(&mut self, key: KeyInput) {
        let len = self.skin_list.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => {
                self.cancel_skin_preview();
                self.mode = Mode::Table;
            }
            (Some(Action::Down), _) => {
                list_step(&mut self.skin_state, len, true);
                self.preview_selected_skin();
            }
            (Some(Action::Up), _) => {
                list_step(&mut self.skin_state, len, false);
                self.preview_selected_skin();
            }
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => {
                list_page(
                    &mut self.skin_state,
                    len,
                    a.page_size(self.picker_page_items),
                    true,
                );
                self.preview_selected_skin();
            }
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => {
                list_page(
                    &mut self.skin_state,
                    len,
                    a.page_size(self.picker_page_items),
                    false,
                );
                self.preview_selected_skin();
            }
            (Some(Action::Accept), _) => {
                self.skin_preview_origin = None;
                if let Some(name) = self
                    .skin_state
                    .selected()
                    .and_then(|i| self.skin_list.get(i).cloned())
                {
                    self.apply_skin(&name);
                }
                self.mode = Mode::Table;
            }
            _ => {}
        }
    }

    /// Reinstall the skin that was active when the picker opened.
    pub(super) fn cancel_skin_preview(&mut self) {
        if let Some((active, palette)) = self.skin_preview_origin.take() {
            crate::theme::set(palette);
            self.active_skin = active;
        }
    }

    /// Install the highlighted skin while the picker is open, without making
    /// it the session skin; `esc` restores the palette captured on open.
    fn preview_selected_skin(&mut self) {
        let Some(name) = self
            .skin_state
            .selected()
            .and_then(|i| self.skin_list.get(i).cloned())
        else {
            return;
        };
        if self.active_skin.as_deref() == Some(name.as_str()) {
            return;
        }
        let palette = crate::theme::resolve_skin(Some(&name), &self.skin_colors);
        crate::theme::set(palette);
        self.active_skin = Some(name);
    }

    pub(super) fn apply_skin(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            self.open_skins();
            return;
        }
        if crate::theme::builtin(&name.to_ascii_lowercase()).is_none() {
            self.flash_warn(&format!("unknown skin: {name}"));
            return;
        }
        let palette = crate::theme::resolve_skin(Some(name), &self.skin_colors);
        crate::theme::set(palette);
        self.skin_preview_origin = None;
        // A manual choice becomes the session skin, so it survives context
        // switches into contexts without a config skin override.
        self.session_skin = Some(name.to_string());
        self.active_skin = Some(name.to_string());
        self.flash = format!("skin: {name}");
        self.flash_err = false;
    }

    /// Re-resolve the skin when the context changes: a skin named by a
    /// cluster/context override file wins, otherwise the session skin (config
    /// `skin.name`, the auto-detected default, or the last `:skin` choice).
    pub(super) fn apply_context_skin(&mut self, override_skin: Option<String>) {
        let Some(name) = override_skin.or_else(|| self.session_skin.clone()) else {
            return;
        };
        if crate::theme::builtin(&name.trim().to_ascii_lowercase()).is_none() {
            self.flash_warn(&format!("unknown skin '{name}' in config"));
            return;
        }
        // The context's skin replaces any picker preview outright.
        self.skin_preview_origin = None;
        let palette = crate::theme::resolve_skin(Some(&name), &self.skin_colors);
        crate::theme::set(palette);
        self.active_skin = Some(name);
    }
}

/// Which lifecycle event is applying a resolved configuration to [`App`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigApplyMode {
    Startup,
    Reload,
    ContextSwitch,
}

/// Warnings collected while applying a [`crate::config::Resolved`] config.
#[derive(Debug, Default)]
pub struct AppliedConfig {
    pub warnings: Vec<String>,
    pub view_warnings: Vec<String>,
}

impl App {
    /// Apply a resolved configuration to [`App`]. Shared across startup,
    /// `:reload`, and `:ctx` switches so all three paths stay in sync; `mode`
    /// gates only intentional lifecycle differences (startup-only session
    /// toggles and journal setup, skin precedence, and layout pruning).
    pub fn apply_config(
        &mut self,
        resolved: crate::config::Resolved,
        mode: ConfigApplyMode,
    ) -> AppliedConfig {
        let cfg = resolved.config;
        let mut warnings = resolved.warnings;

        if matches!(mode, ConfigApplyMode::Startup) {
            if let Err(error) = self.journal.configure(&cfg.journal) {
                warnings.push(error);
            }
            self.compact = cfg.compact_mode;
            self.detail.wrap = cfg.detail_wrap;
            self.rbac.rule_list = cfg.rbac_rule_list;
            self.mouse_enabled = cfg.mouse.unwrap_or(false);
        }

        self.mouse_scroll_lines =
            crate::config::mouse_scroll_lines(cfg.mouse_scroll_lines, &mut warnings);
        warnings.extend(cfg.validation_warnings());

        self.user_aliases = cfg.aliases;
        self.namespace_favorites = cfg.favorite_namespaces;
        self.remember_sort = cfg.remember_sort.unwrap_or(true);
        self.hide_header = cfg.hide_header;
        self.terminal_title = cfg.terminal_title.unwrap_or(true);
        self.update_check = cfg.update_check.unwrap_or(true);
        self.save_dir = cfg.save_dir;
        self.plugins = cfg.plugins;
        self.bookmarks = cfg.bookmarks;
        self.workspaces = cfg.workspaces;
        self.guardrails = cfg.guardrails;
        self.debug = cfg.debug;
        self.bundle_cfg = cfg.bundle;
        self.pvc_cfg = cfg.pvc_explore;
        let logs_fullscreen = cfg.logs.fullscreen;
        self.apply_logs_config(cfg.logs);
        if matches!(mode, ConfigApplyMode::Startup) {
            // Seed the session toggle once; later `F` presses (and per-context
            // config reloads) don't fight the user's in-session choice.
            self.logs.fullscreen = logs_fullscreen;
        }
        self.fleet_cfg = cfg.fleet;
        // Running forwards keep running; config updates only refresh saved definitions.
        self.forwards_cfg = cfg.forwards;
        self.notify_cfg = cfg.notify;

        warnings.extend(self.configure_keys(&cfg.keys));

        let (views, view_warnings) = crate::views::compile(&cfg.views);
        self.user_views = views;
        warnings.extend(view_warnings.iter().cloned());
        if !matches!(mode, ConfigApplyMode::Startup) {
            warnings.extend(self.prune_layouts());
        }

        let (thresholds, threshold_warnings) = crate::thresholds::compile(&cfg.thresholds);
        self.thresholds = thresholds;
        warnings.extend(threshold_warnings);

        let (node_roles, role_warnings) = cfg.node_roles.compile();
        self.node_roles = Arc::new(node_roles);
        warnings.extend(role_warnings);

        let (log_provider, provider_warnings) =
            crate::providers::compile(cfg.providers.logs.as_ref());
        self.log_provider = log_provider;
        warnings.extend(provider_warnings);

        let (log_link, link_warnings) = crate::providers::compile_link(cfg.providers.logs.as_ref());
        self.log_link = log_link;
        self.log_provider_configured = cfg.providers.logs.is_some();
        warnings.extend(link_warnings);

        let (metrics_provider, metrics_warnings) =
            crate::providers::compile_metrics(cfg.providers.metrics.as_ref());
        self.metrics_provider = metrics_provider;
        warnings.extend(metrics_warnings);

        self.skin_colors = cfg.skin.colors;
        self.readonly = self.readonly_override.unwrap_or(cfg.readonly);
        let (badge, badge_warnings) = cfg.context_badge.compile();
        self.context_badge = badge;
        warnings.extend(badge_warnings);
        self.configure_native_describe(cfg.experimental.native_describe);

        self.cluster.set_user_aliases(&self.user_aliases);
        if matches!(mode, ConfigApplyMode::Reload) && self.api_resources_active() {
            self.populate_api_resources_store();
        }

        crate::theme::set_background(cfg.skin.background);
        crate::theme::set_cursor_style(crate::theme::resolve_cursor_style(
            cfg.skin.cursor.as_deref(),
        ));
        if matches!(mode, ConfigApplyMode::Reload)
            // The skin named by the base config (if any) becomes the session skin
            // again — a reload is an explicit "use what the files say now". With
            // none configured, the current session skin (auto-detected or the last
            // `:skin` choice) stays put.
            && let Some(name) = self.config.resolve_read_only("", "").config.skin.name
        {
            self.session_skin = Some(name);
        }
        let skin_name = match mode {
            ConfigApplyMode::Startup => resolved
                .skin_override
                .as_deref()
                .or(self.active_skin.as_deref())
                .or(self.session_skin.as_deref())
                .or(cfg.skin.name.as_deref()),
            ConfigApplyMode::Reload | ConfigApplyMode::ContextSwitch => resolved
                .skin_override
                .as_deref()
                .or(self.session_skin.as_deref()),
        };
        warnings.extend(crate::theme::validate_skin(skin_name, &self.skin_colors));
        warnings.extend(crate::theme::validate_cursor_style(
            cfg.skin.cursor.as_deref(),
        ));
        if !matches!(mode, ConfigApplyMode::Startup) {
            self.apply_context_skin(resolved.skin_override);
        }

        self.config_warnings = warnings.clone();
        AppliedConfig {
            warnings,
            view_warnings,
        }
    }

    /// `:reload` — re-read the configuration from disk and apply it live:
    /// aliases, plugins, custom views, the log provider, skin (+ per-swatch overrides),
    /// background fill, and read-only mode. Launch defaults (`default_namespace`/`default_resource`)
    /// are deliberately not re-applied — a reload must never yank the current
    /// view. A reload that fails validation keeps the last known-good config
    /// active and reports the precise error (file, key, what's wrong) instead.
    pub(super) fn reload_config(&mut self) {
        let loader = match self.config.reload() {
            Ok(l) => l,
            Err(e) => {
                self.config_warnings = vec![e];
                self.flash_warn(
                    "config reload failed — previous config kept (:config for details)",
                );
                return;
            }
        };
        self.config = loader;
        let resolved = self
            .config
            .resolve(&self.cluster.context, &self.cluster.cluster_name);
        self.apply_config(resolved, ConfigApplyMode::Reload);
        self.refresh_view_spec();
        self.apply_view_sort();
        if self.config_warnings.is_empty() {
            self.flash = "config reloaded".into();
            self.flash_err = false;
        } else {
            self.flash_warn(&format!(
                "config reloaded with {} warning(s) — :config for details",
                self.config_warnings.len()
            ));
        }
    }

    /// `:config` — a document view of the configuration currently in effect:
    /// every source path (and whether it loaded), the active skin and mode,
    /// and any validation errors/warnings from the last (re)load.
    pub(super) fn open_config_info(&mut self) {
        self.set_return_mode();
        let mut lines: Vec<String> = vec!["Sources".into()];
        for path in self.config.xdg_dropin_paths() {
            lines.push(format!(
                "  {} ({})",
                path.display(),
                crate::config::dropin_state(&path)
            ));
        }
        let base_paths = self.config.base_paths();
        if base_paths.is_empty() {
            lines.push("  no config directory - using defaults".into());
        }
        let cached_path = self.config.base_path();
        for path in &base_paths {
            let cached = self.config.has_base() && cached_path.as_ref() == Some(path);
            let state = if base_paths.len() > 1 && cached {
                "conflict - previous config kept"
            } else if base_paths.len() > 1 {
                "conflict - skipped"
            } else if cached {
                "loaded"
            } else if self.config.has_base() {
                "not loaded - previous config kept"
            } else if path.exists() {
                "invalid - using defaults"
            } else {
                "absent - using defaults"
            };
            lines.push(format!("  {} ({state})", path.display()));
        }
        if self.config.has_base()
            && let Some(path) = cached_path
            && !base_paths.contains(&path)
        {
            lines.push(format!("  {} (previous config kept)", path.display()));
        }
        for path in self.config.dropin_paths() {
            lines.push(format!(
                "  {} ({})",
                path.display(),
                crate::config::dropin_state(&path)
            ));
        }
        for path in self
            .config
            .override_paths(&self.cluster.context, &self.cluster.cluster_name)
        {
            lines.push(format!(
                "  {} ({})",
                path.display(),
                crate::config::file_state(&path)
            ));
        }
        lines.push(String::new());
        lines.push("Active".into());
        lines.push(format!(
            "  skin: {}",
            self.active_skin.as_deref().unwrap_or("auto")
        ));
        lines.push(format!("  readonly: {}", self.readonly));
        lines.push(format!("  aliases: {}", self.user_aliases.len()));
        lines.push(format!("  plugins: {}", self.plugins.len()));
        lines.push(String::new());
        if self.config_warnings.is_empty() {
            lines.push("No validation warnings.".into());
        } else {
            lines.push(format!("Warnings [{}]", self.config_warnings.len()));
            for w in &self.config_warnings {
                for (i, l) in w.lines().enumerate() {
                    let bullet = if i == 0 { "• " } else { "  " };
                    lines.push(format!("  {bullet}{l}"));
                }
            }
        }
        self.detail = Scrollable {
            wrap: self.detail.wrap,
            title: "config — :reload to re-read".into(),
            lines: lines.into(),
            ..Default::default()
        };
        self.mode = Mode::Detail;
    }

    /// Stop (kill) the selected forward. Others keep running.
    pub(super) fn stop_selected_port_forward(&mut self) {
        let Some(i) = self.pf_state.selected() else {
            return;
        };
        if i >= self.port_forwards.len() {
            return;
        }
        let mut pf = self.port_forwards.remove(i);
        pf.stop();
        self.flash = format!("stopped port-forward {}", pf.label());
        self.flash_err = false;
        // A stopped configured forward reappears in the stopped tail, so
        // clamp against the combined list.
        let len = self.port_forwards.len() + self.stopped_configured_forwards().len();
        self.pf_state
            .select(if len == 0 { None } else { Some(i.min(len - 1)) });
    }

    pub(super) fn do_scale(&mut self, targets: Vec<(String, String)>, replicas: i32) {
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let label = self.action_label(&targets);
        self.note_action(format!("scale to {replicas}"), label);
        let progress = if let [(name, _)] = targets.as_slice() {
            format!("scaling {name} → {replicas}…")
        } else {
            format!(
                "scaling {} {} → {replicas}…",
                targets.len(),
                self.kind_plural
            )
        };
        let claim = self.claim_status(progress);
        self.clear_marks();
        let ok_message = if let [(name, _)] = targets.as_slice() {
            format!("scaled {name} → {replicas}")
        } else {
            format!("scaled {} {} → {replicas}", targets.len(), self.kind_plural)
        };
        self.spawn_patch_action(
            kind,
            targets,
            ActionPatch::Scale(scale_patch(replicas)),
            claim,
            ok_message,
            |name, _, e| format!("scale {name} failed: {e}"),
        );
    }

    /// `t` on a pod row: open the file-transfer menu for the selected pod,
    /// pinned to its default container; the container picker's `t` picks
    /// another one.
    pub(super) fn request_transfer(&mut self) {
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let container = default_container(obj);
        self.open_transfer_menu(ns, name, container);
    }

    /// Open the download/upload choice for `pod`. A menu rather than a prompt
    /// straight away, so the direction is always an explicit, visible choice.
    pub(super) fn open_transfer_menu(
        &mut self,
        ns: String,
        pod: String,
        container: Option<String>,
    ) {
        self.transfer_target = Some((ns, pod, container));
        self.transfer_menu_state.select(Some(0));
        self.mode = Mode::TransferMenu;
    }

    pub(super) fn key_transfer_menu(&mut self, key: KeyInput) {
        let len = TRANSFER_MENU_ITEMS.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => {
                self.transfer_target = None;
                self.mode = Mode::Table;
            }
            (Some(Action::Down), _) => list_step(&mut self.transfer_menu_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.transfer_menu_state, len, false),
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                &mut self.transfer_menu_state,
                len,
                a.page_size(self.picker_page_items),
                true,
            ),
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                &mut self.transfer_menu_state,
                len,
                a.page_size(self.picker_page_items),
                false,
            ),
            (Some(Action::Accept), _) => {
                let choice = self
                    .transfer_menu_state
                    .selected()
                    .and_then(|i| TRANSFER_MENU_ITEMS.get(i))
                    .copied();
                self.mode = Mode::Table;
                let Some((ns, pod, container)) = self.transfer_target.take() else {
                    return;
                };
                match choice {
                    Some("Download from pod") => self.prompt_transfer(ns, pod, container, false),
                    // Upload writes into the container's filesystem — a
                    // mutation, unlike download.
                    Some("Upload to pod") if !self.deny_readonly() => {
                        self.prompt_transfer(ns, pod, container, true);
                    }
                    _ => {} // "Cancel" or nothing selected — do nothing.
                }
            }
            _ => {}
        }
    }

    /// First of the two transfer prompts: the source path (remote for a
    /// download, local for an upload). `key_prompt` chains into the
    /// destination prompt with the answer.
    pub(super) fn prompt_transfer(
        &mut self,
        ns: String,
        pod: String,
        container: Option<String>,
        upload: bool,
    ) {
        let target = match &container {
            Some(c) => format!("{pod}:{c}"),
            None => pod.clone(),
        };
        self.prompt_label = if upload {
            format!("Upload to {target} — local file:")
        } else {
            format!("Download from {target} — remote path:")
        };
        self.prompt_input.clear();
        self.arm_prompt(PromptKind::Transfer {
            ns,
            pod,
            container,
            upload,
            src: None,
        });
        self.mode = Mode::Prompt;
    }

    /// Run the fully-specified transfer. Downloads start straight away; an
    /// upload writes into the pod, so it passes through the `transfer`
    /// guardrail first (no default confirmation, like shell).
    pub(super) fn do_transfer(
        &mut self,
        ns: String,
        pod: String,
        container: Option<String>,
        upload: bool,
        src: String,
        dest: String,
    ) {
        if let Err(e) = self.cp_argv(&ns, &pod, container.as_deref(), upload, &src, &dest) {
            self.flash_warn(&e);
            return;
        }
        if !upload {
            self.start_transfer(ns, pod, container, false, src, dest);
            return;
        }
        let targets = [(pod.clone(), ns.clone())];
        let Some(level) = self.guard("transfer", "pods", &targets, ConfirmLevel::None) else {
            return;
        };
        let label = format!("Upload {src} to {pod}:{dest}?");
        let hint = pod.clone();
        self.begin_guarded(
            ConfirmAction::Transfer {
                ns,
                pod,
                container,
                upload: true,
                src,
                dest,
            },
            label,
            level,
            hint,
        );
    }

    /// `kubectl exec` up to and including `--`, pinned to the active context.
    /// What a script's argv is appended to.
    ///
    /// `stdin` asks for `-i`, which is not a convenience: a script that has to
    /// notice sofka went away can only do it by reading end-of-input, and
    /// without a stdin stream it gets that immediately.
    pub(super) fn exec_prefix(
        &self,
        ns: &str,
        pod: &str,
        container: Option<&str>,
        stdin: bool,
    ) -> Vec<String> {
        let mut argv = self.kubectl_base();
        argv.push("exec".into());
        if stdin {
            argv.push("-i".into());
        }
        argv.extend(["-n".into(), ns.to_string(), pod.to_string()]);
        if let Some(c) = container {
            argv.extend(["-c".into(), c.to_string()]);
        }
        argv.push("--".into());
        argv
    }

    /// Validate paths and build the `kubectl cp` argv for a transfer, pinned
    /// to the active context. `--` terminates flag parsing before paths, and
    /// `:` is rejected because `kubectl cp` splits on `:` to separate pod from
    /// path.
    pub(super) fn cp_argv(
        &self,
        ns: &str,
        pod: &str,
        container: Option<&str>,
        upload: bool,
        src: &str,
        dest: &str,
    ) -> Result<Vec<String>, String> {
        for (label, value) in [
            ("namespace", ns),
            ("pod", pod),
            ("source path", src),
            ("destination path", dest),
        ] {
            if value.contains(':') {
                return Err(format!(
                    "kubectl cp cannot address {label} {value:?} — a ':' separates pod from path"
                ));
            }
        }
        let (from, to) = if upload {
            (src.to_string(), format!("{pod}:{dest}"))
        } else {
            (format!("{pod}:{src}"), dest.to_string())
        };
        let mut argv = self.kubectl_base();
        argv.extend(["cp".into(), "-n".into(), ns.to_string()]);
        if let Some(c) = container {
            argv.extend(["-c".into(), c.to_string()]);
        }
        argv.push("--".into());
        argv.push(from);
        argv.push(to);
        Ok(argv)
    }

    /// Run `kubectl cp` off-thread, reporting progress and flashing the
    /// outcome. Not a foreground `Suspend::Shell` — cp is non-interactive
    /// (and silent on success), and a large copy would otherwise freeze the
    /// UI for its whole duration.
    ///
    /// Silent for its whole duration is also why it is measured: `cp` reports
    /// nothing between "started" and "finished", so `super::transfer` samples
    /// the destination instead and the size column of the row it came from
    /// fills as the bytes land.
    pub(super) fn start_transfer(
        &mut self,
        ns: String,
        pod: String,
        container: Option<String>,
        upload: bool,
        src: String,
        dest: String,
    ) {
        let job = match self.begin_transfer(ns, pod, container, upload, src, dest) {
            Ok(job) => job,
            Err(e) => {
                self.flash_warn(&e);
                return;
            }
        };
        // Never under test: `kubectl cp` here would reach the developer's own
        // current context. Everything the tests need is either in the job
        // (which they build the same way) or in the messages the task would
        // have sent, which they feed by hand.
        if !cfg!(test) {
            tokio::spawn(super::transfer::run_transfer(job));
        }
    }

    /// Claim the status bar, register the row the bar goes on, and gather
    /// everything the background copy needs. Separate from the spawn so a
    /// test can check the wiring — which end is which, which exec asks for
    /// stdin — without a cluster to run it against.
    pub(super) fn begin_transfer(
        &mut self,
        ns: String,
        pod: String,
        container: Option<String>,
        upload: bool,
        src: String,
        dest: String,
    ) -> Result<super::transfer::TransferJob, String> {
        let argv = self.cp_argv(&ns, &pod, container.as_deref(), upload, &src, &dest)?;
        let (from, to) = (&argv[argv.len() - 2], &argv[argv.len() - 1]);
        let label = format!("copying {from} → {to}");
        self.note_action(
            if upload { "cp upload" } else { "cp download" },
            format!("{pod} in {ns}"),
        );
        let claim = self.claim_status(format!("{label}…"));
        self.acquire_pvc_helper_transfer(&ns, &pod, claim);
        let known = self.register_transfer(claim, label, upload, &src);
        Ok(super::transfer::TransferJob {
            cp: argv,
            // `-i` for an upload only: its watcher stops when stdin closes,
            // and a download's one-shot `du` has nothing to wait for.
            exec: self.exec_prefix(&ns, &pod, container.as_deref(), upload),
            upload,
            src,
            dest,
            known,
            claim,
            generation: self.generation,
            tx: self.tx.clone(),
        })
    }

    /// Open the `t` action menu (Flux suspend/resume, CronJob
    /// trigger/suspend/resume) for the marked rows, or the current selection
    /// if none are marked. A menu, not a single-key toggle — suspending
    /// something always takes an explicit, visible choice (`j`/`k` + Enter)
    /// rather than one accidental keystroke.
    pub(super) fn request_flux_menu(&mut self) {
        if self.deny_readonly() {
            return;
        }
        if !self.flux_suspendable() && !self.cronjob_kind() && !self.argocd_kind() {
            self.flash_warn("suspend/resume only applies to CronJobs, Flux resources (ks/hr/HelmCharts/git-, helm-, oci-repos, buckets, image automation, alerts, receivers, ResourceSets, input providers, FluxInstances, Terraforms), and ArgoCD Applications/ApplicationSets");
            return;
        }
        let targets = self.action_targets();
        if targets.is_empty() {
            return;
        }
        self.action_menu_targets = targets;
        self.action_menu_objects = self.action_target_objects();
        self.action_menu_kind = self.kind.clone();
        self.action_menu_return = Mode::Table;
        self.action_menu_selective.clear();
        self.flux_menu_state.select(Some(0));
        self.mode = Mode::FluxMenu;
    }

    pub(super) fn key_flux_menu(&mut self, key: KeyInput) {
        let items = self.action_menu_items();
        let len = items.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => {
                self.action_menu_targets.clear();
                self.action_menu_objects.clear();
                self.action_menu_kind = None;
                self.action_menu_selective.clear();
                self.mode = std::mem::replace(&mut self.action_menu_return, Mode::Table);
            }
            (Some(Action::Down), _) => list_step(&mut self.flux_menu_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.flux_menu_state, len, false),
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                &mut self.flux_menu_state,
                len,
                a.page_size(self.picker_page_items),
                true,
            ),
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                &mut self.flux_menu_state,
                len,
                a.page_size(self.picker_page_items),
                false,
            ),
            (Some(Action::Accept), _) => {
                let choice = self
                    .flux_menu_state
                    .selected()
                    .and_then(|i| items.get(i))
                    .copied();
                let targets = std::mem::take(&mut self.action_menu_targets);
                let objects = std::mem::take(&mut self.action_menu_objects);
                let kind = self.action_menu_kind.take().or_else(|| self.kind.clone());
                let selective = std::mem::take(&mut self.action_menu_selective);
                let back = std::mem::replace(&mut self.action_menu_return, Mode::Table);
                let from_argocd = back == Mode::Argocd;
                self.mode = back;
                if choice.is_some_and(|c| c != "Cancel") && self.deny_readonly() {
                    return;
                }
                let is_argocd = kind.as_ref().is_some_and(Self::is_argocd_kind);
                match choice {
                    Some("Suspend") => {
                        if is_argocd && let Some(kind) = kind {
                            self.do_argocd_suspend(kind, targets, true, from_argocd);
                        } else {
                            self.do_flux_suspend(targets, true);
                        }
                    }
                    Some("Resume") => {
                        if is_argocd && let Some(kind) = kind {
                            self.do_argocd_suspend(kind, targets, false, from_argocd);
                        } else {
                            self.do_flux_suspend(targets, false);
                        }
                    }
                    Some("Reconcile now" | "Force reconcile") => {
                        self.do_flux_reconcile(targets, choice == Some("Force reconcile"));
                    }
                    Some("Refresh" | "Hard refresh") => {
                        if let Some(kind) = kind {
                            self.do_argocd_refresh(
                                kind,
                                targets,
                                choice == Some("Hard refresh"),
                                from_argocd,
                            );
                        }
                    }
                    Some("Sync now") => {
                        if let Some(kind) = kind {
                            self.do_argocd_sync(kind, targets, false, from_argocd, Vec::new());
                        }
                    }
                    Some("Sync with prune") => {
                        if let Some(kind) = kind {
                            self.request_argocd_sync_prune(kind, targets, from_argocd, Vec::new());
                        }
                    }
                    Some("Sync selected") => {
                        if let Some(kind) = kind {
                            self.do_argocd_sync(kind, targets, false, from_argocd, selective);
                        }
                    }
                    Some("Sync selected with prune") => {
                        if let Some(kind) = kind {
                            self.request_argocd_sync_prune(kind, targets, from_argocd, selective);
                        }
                    }
                    Some("Trigger now") => self.do_trigger_cronjobs(objects),
                    _ => {} // "Cancel" or nothing selected — do nothing.
                }
            }
            _ => {}
        }
    }

    pub(super) fn do_flux_suspend(&mut self, targets: Vec<(String, String)>, suspend: bool) {
        let Some(kind) = self.kind.clone() else {
            return;
        };
        // `request_flux_menu` checks this, but the menu stays open across
        // watch updates: if the selected row is deleted while it's up, Enter
        // would otherwise flash "suspended 0 …" for a patch loop that ran zero
        // times.
        if targets.is_empty() {
            return;
        }
        let label = self.action_label(&targets);
        self.note_action(if suspend { "suspend" } else { "resume" }, label);
        let verb = if suspend { "suspending" } else { "resuming" };
        let verb_done = if suspend { "suspended" } else { "resumed" };
        let progress = if targets.len() == 1 {
            format!("{verb} {}…", targets[0].0)
        } else {
            format!("{verb} {} {}…", targets.len(), self.kind_plural)
        };
        let claim = self.claim_status(progress);
        self.clear_marks();
        let ok_message = if targets.len() == 1 {
            format!("{verb_done} {}", targets[0].0)
        } else {
            format!("{verb_done} {} {}", targets.len(), self.kind_plural)
        };
        let patch = if self.flux_operator_kind() {
            let now = k8s_openapi::jiff::Timestamp::now().to_string();
            operator_suspend_patch(suspend, &now)
        } else {
            suspend_patch(suspend)
        };
        self.spawn_patch_action(
            kind,
            targets,
            Patch::Merge(patch),
            claim,
            ok_message,
            move |name, _, e| format!("{verb} {name} failed: {e}"),
        );
    }

    /// Request Flux reconciliation. Force also requests a Helm install or upgrade.
    pub(super) fn do_flux_reconcile(&mut self, targets: Vec<(String, String)>, force: bool) {
        let Some(kind) = self.kind.clone() else {
            return;
        };
        if targets.is_empty() {
            return; // see `do_flux_suspend`
        }
        let now = k8s_openapi::jiff::Timestamp::now().to_string();
        let action = if force {
            "force reconcile"
        } else {
            "reconcile"
        };
        let verb = if force {
            "force reconciling"
        } else {
            "reconciling"
        };
        let label = self.action_label(&targets);
        self.note_action(action, label);
        let progress = if targets.len() == 1 {
            format!("{verb} {}…", targets[0].0)
        } else {
            format!("{verb} {} {}…", targets.len(), self.kind_plural)
        };
        let claim = self.claim_status(progress);
        self.clear_marks();
        // The controller processes the annotations after the patch succeeds.
        let ok_message = if targets.len() == 1 {
            format!("{action} requested: {}", targets[0].0)
        } else {
            format!("{action} requested: {} {}", targets.len(), self.kind_plural)
        };
        self.spawn_patch_action(
            kind,
            targets,
            Patch::Merge(reconcile_patch(&now, force)),
            claim,
            ok_message,
            move |name, _, e| format!("{action} {name} failed: {e}"),
        );
    }

    /// Suspend/resume an ArgoCD Application or ApplicationSet. Applications
    /// stash `spec.syncPolicy.automated` into a base64 annotation on suspend
    /// and restore it on resume — so `prune`, `selfHeal`, and `allowEmpty`
    /// survive the round-trip. ApplicationSets stash `applicationsSync` and set
    /// it to `create-only` on suspend (no `none` mode exists). Each target is
    /// GET-then-patched so the stash is built from the live object.
    pub(super) fn do_argocd_suspend(
        &mut self,
        kind: Kind,
        targets: Vec<(String, String)>,
        suspend: bool,
        from_argocd: bool,
    ) {
        if targets.is_empty() {
            return; // see `do_flux_suspend`
        }
        let plural = kind.ar.plural.clone();
        let label = self.action_label(&targets);
        self.note_action(if suspend { "suspend" } else { "resume" }, label);
        let verb = if suspend { "suspending" } else { "resuming" };
        let verb_done = if suspend { "suspended" } else { "resumed" };
        let progress = if targets.len() == 1 {
            format!("{verb} {}…", targets[0].0)
        } else {
            format!("{verb} {} {plural}…", targets.len())
        };
        let claim = self.claim_status(progress);
        if from_argocd {
            self.argocd_refresh_claims.insert(claim);
            self.argocd_marked.clear();
        } else {
            self.clear_marks();
        }
        let ok_message = if targets.len() == 1 {
            format!("{verb_done} {}", targets[0].0)
        } else {
            format!("{verb_done} {} {plural}", targets.len())
        };
        let is_app = Self::is_argocd_app_kind(&kind);
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            const MAX_ATTEMPTS: usize = 5;
            let mut errors = Vec::new();
            for (name, ns) in targets {
                let api = kind.api(client.clone(), &ns);
                for attempt in 1..=MAX_ATTEMPTS {
                    let obj = match api.get(&name).await {
                        Ok(o) => o,
                        Err(e) => {
                            errors.push(format!("{verb} {name} failed: {e}"));
                            break;
                        }
                    };
                    let patch = if is_app {
                        Patch::Merge(argocd_suspend_patch(&obj, suspend))
                    } else {
                        Patch::Merge(argocd_appset_suspend_patch(&obj, suspend))
                    };
                    match api.patch(&name, &PatchParams::default(), &patch).await {
                        Ok(_) => break,
                        Err(kube::Error::Api(status))
                            if status.code == 409 && attempt < MAX_ATTEMPTS =>
                        {
                            continue;
                        }
                        Err(e) => {
                            errors.push(format!("{verb} {name} failed: {e}"));
                            break;
                        }
                    }
                }
            }
            let err = !errors.is_empty();
            let message = if err { errors.join("; ") } else { ok_message };
            let _ = tx
                .send(Msg::Flash {
                    generation: genr,
                    claim,
                    message,
                    err,
                })
                .await;
        });
    }

    /// Ask the ArgoCD controller to re-compare Applications against Git. The
    /// patch only requests a comparison, so it does not confirm; with
    /// automated sync enabled, an OutOfSync result then syncs (and prunes, if
    /// configured) as the next periodic reconcile would.
    pub(super) fn do_argocd_refresh(
        &mut self,
        kind: Kind,
        targets: Vec<(String, String)>,
        hard: bool,
        from_argocd: bool,
    ) {
        if targets.is_empty() {
            return; // see `do_flux_suspend`
        }
        let plural = kind.ar.plural.clone();
        let now = k8s_openapi::jiff::Timestamp::now().to_string();
        let (action, verb) = if hard {
            ("hard refresh", "hard refreshing")
        } else {
            ("refresh", "refreshing")
        };
        let label = self.action_label(&targets);
        self.note_action(action, label);
        let progress = if targets.len() == 1 {
            format!("{verb} {}…", targets[0].0)
        } else {
            format!("{verb} {} {plural}…", targets.len())
        };
        let claim = self.claim_status(progress);
        if from_argocd {
            self.argocd_refresh_claims.insert(claim);
            self.argocd_marked.clear();
        } else {
            self.clear_marks();
        }
        let ok_message = if targets.len() == 1 {
            format!("{action} requested: {}", targets[0].0)
        } else {
            format!("{action} requested: {} {plural}", targets.len())
        };
        self.spawn_patch_action(
            kind,
            targets,
            Patch::Merge(argocd_refresh_patch(hard, &now)),
            claim,
            ok_message,
            move |name, _, e| format!("{action} {name} failed: {e}"),
        );
    }

    /// Trigger an ArgoCD Application sync by patching the top-level `operation`
    /// field — the same mechanism the ArgoCD API server's `SyncApplication`
    /// endpoint uses. Each target is GET-then-patched so `syncOptions` and
    /// `retry` are copied from the live `spec.syncPolicy` (the controller reads
    /// them only from `operation`, while filling in the revision from
    /// `spec.source`). A target whose operation is still pending or running is
    /// refused, as `SyncApplication` does; the other targets still sync.
    pub(super) fn do_argocd_sync(
        &mut self,
        kind: Kind,
        targets: Vec<(String, String)>,
        prune: bool,
        from_argocd: bool,
        resources: Vec<crate::argocd::ResourceRef>,
    ) {
        if targets.is_empty() {
            return; // see `do_flux_suspend`
        }
        let plural = kind.ar.plural.clone();
        let (verb, suffix) = if prune {
            ("sync with prune", " with prune")
        } else {
            ("sync", "")
        };
        let selective_scope = match resources.as_slice() {
            [] => None,
            [one] => Some(one.label()),
            many => Some(format!("{} resources", many.len())),
        };
        let label = match &selective_scope {
            Some(scope) => format!("{scope} in {}", self.action_label(&targets)),
            None => self.action_label(&targets),
        };
        self.note_action(verb, label);
        let progress = match (&selective_scope, targets.as_slice()) {
            (Some(scope), [(name, _)]) => format!("syncing {scope} in {name}{suffix}…"),
            (_, [(name, _)]) => format!("syncing {name}{suffix}…"),
            _ => format!("syncing {} {plural}{suffix}…", targets.len()),
        };
        let claim = self.claim_status(progress);
        if from_argocd {
            self.argocd_refresh_claims.insert(claim);
            self.argocd_marked.clear();
        } else {
            self.clear_marks();
        }
        let ok_message = match (&selective_scope, targets.as_slice()) {
            (Some(scope), [(name, _)]) => format!("{verb} requested: {scope} in {name}"),
            (_, [(name, _)]) => format!("{verb} requested: {name}"),
            _ => format!("{verb} requested: {} {plural}", targets.len()),
        };
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            const MAX_ATTEMPTS: usize = 5;
            let mut errors = Vec::new();
            for (name, ns) in targets {
                let api = kind.api(client.clone(), &ns);
                for attempt in 1..=MAX_ATTEMPTS {
                    let obj = match api.get(&name).await {
                        Ok(o) => o,
                        Err(e) => {
                            errors.push(format!("{verb} {name} failed: {e}"));
                            break;
                        }
                    };
                    let patch = match argocd_sync_patch(&obj, prune, &resources) {
                        Ok(patch) => Patch::Merge(patch),
                        Err(reason) => {
                            errors.push(format!("{verb} {name} failed: {reason}"));
                            break;
                        }
                    };
                    match api.patch(&name, &PatchParams::default(), &patch).await {
                        Ok(_) => break,
                        Err(kube::Error::Api(status))
                            if status.code == 409 && attempt < MAX_ATTEMPTS =>
                        {
                            continue;
                        }
                        Err(e) => {
                            errors.push(format!("{verb} {name} failed: {e}"));
                            break;
                        }
                    }
                }
            }
            let err = !errors.is_empty();
            let message = if err { errors.join("; ") } else { ok_message };
            let _ = tx
                .send(Msg::Flash {
                    generation: genr,
                    claim,
                    message,
                    err,
                })
                .await;
        });
    }

    /// Ask before a pruning sync: it deletes every resource the Application
    /// manages that is no longer in Git (or only the targeted resources in a
    /// selective sync). Gated by `prune` guardrails.
    pub(super) fn request_argocd_sync_prune(
        &mut self,
        kind: Kind,
        targets: Vec<(String, String)>,
        from_argocd: bool,
        resources: Vec<crate::argocd::ResourceRef>,
    ) {
        if targets.is_empty() {
            return; // see `do_flux_suspend`
        }
        let plural = kind.ar.plural.clone();
        let Some(level) = self.guard("prune", &plural, &targets, ConfirmLevel::Plain) else {
            return;
        };
        let (label, name_hint) = if !resources.is_empty()
            && let [(name, ns)] = targets.as_slice()
        {
            let scope = match resources.as_slice() {
                [one] => one.label(),
                many => format!("{} resources", many.len()),
            };
            (
                format!(
                    "Sync {scope} in {name} ({ns}) with prune? Targeted resources no longer in Git are deleted."
                ),
                name.clone(),
            )
        } else {
            match targets.as_slice() {
                [(name, ns)] => (
                    format!(
                        "Sync {name} in {ns} with prune? Resources no longer in Git are deleted."
                    ),
                    name.clone(),
                ),
                many => (
                    format!(
                        "Sync {} {plural} with prune? Resources no longer in Git are deleted.",
                        many.len()
                    ),
                    many.len().to_string(),
                ),
            }
        };
        self.begin_guarded(
            ConfirmAction::ArgocdSyncPrune {
                kind,
                targets,
                from_argocd,
                resources,
            },
            label,
            level,
            name_hint,
        );
    }

    /// Run the marked CronJobs (or the current selection) immediately by
    /// creating a Job from each one's jobTemplate — what `kubectl create job
    /// --from=cronjob/…` does, manual-instantiate annotation and owner
    /// reference included. Works on suspended CronJobs too (the suspend flag
    /// only gates the schedule, not manually created Jobs).
    pub(super) fn do_trigger_cronjobs(&mut self, objs: Vec<DynamicObject>) {
        // Seconds-resolution suffix: unique enough for a manual action, and a
        // repeat trigger of the same CronJob within a second fails loudly
        // with AlreadyExists rather than silently double-running.
        let suffix = format!("{:x}", k8s_openapi::jiff::Timestamp::now().as_second());
        let jobs: Vec<(String, String, Value)> = objs
            .iter()
            .filter_map(|o| {
                let name = o.metadata.name.clone()?;
                let ns = o.metadata.namespace.clone().unwrap_or_default();
                let job = cronjob_manual_job(o, &suffix)?;
                Some((name, ns, job))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let targets: Vec<(String, String)> = jobs
            .iter()
            .map(|(name, ns, _)| (name.clone(), ns.clone()))
            .collect();
        let label = self.action_label(&targets);
        self.note_action("trigger", label);
        let progress = if jobs.len() == 1 {
            format!("triggering {}…", jobs[0].0)
        } else {
            format!("triggering {} {}…", jobs.len(), self.kind_plural)
        };
        let claim = self.claim_status(progress);
        self.clear_marks();
        let done_label = if jobs.len() == 1 {
            format!("triggered {}", jobs[0].0)
        } else {
            format!("triggered {} {}", jobs.len(), self.kind_plural)
        };
        let job_ar = ApiResource {
            group: "batch".into(),
            version: "v1".into(),
            api_version: "batch/v1".into(),
            kind: "Job".into(),
            plural: "jobs".into(),
        };
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let mut errors = Vec::new();
            for (name, ns, job) in jobs {
                let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), &ns, &job_ar);
                let job: DynamicObject = match serde_json::from_value(job) {
                    Ok(j) => j,
                    Err(e) => {
                        errors.push(format!("trigger {name} failed: {e}"));
                        continue;
                    }
                };
                if let Err(e) = api.create(&PostParams::default(), &job).await {
                    errors.push(format!("trigger {name} failed: {e}"));
                }
            }
            let err = !errors.is_empty();
            let message = if err { errors.join("; ") } else { done_label };
            let _ = tx
                .send(Msg::Flash {
                    generation: genr,
                    claim,
                    message,
                    err,
                })
                .await;
        });
    }

    /// Force an immediate External Secrets Operator refresh on the marked rows
    /// (or the current selection), matching the k9s external-secrets plugin.
    pub(super) fn request_refresh_es(&mut self) {
        if self.deny_readonly() {
            return;
        }
        if !EXTERNAL_SECRET_KINDS.contains(&self.kind_plural.as_str()) {
            self.flash_warn(
                "refresh only applies to external secrets (externalsecrets, pushsecrets)",
            );
            return;
        }
        let targets = self.action_targets();
        if targets.is_empty() {
            return;
        }
        self.do_refresh_es(targets);
    }

    /// Stamp the `force-sync` annotation ESO watches to reconcile a secret out
    /// of band — the same annotation the k9s plugin overwrites. The value only
    /// has to change to trigger a sync; a unix timestamp mirrors k9s' `date +%s`.
    pub(super) fn do_refresh_es(&mut self, targets: Vec<(String, String)>) {
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let now = k8s_openapi::jiff::Timestamp::now().as_second().to_string();
        let label = self.action_label(&targets);
        self.note_action("refresh", label);
        let progress = if targets.len() == 1 {
            format!("refreshing {}…", targets[0].0)
        } else {
            format!("refreshing {} {}…", targets.len(), self.kind_plural)
        };
        let claim = self.claim_status(progress);
        self.clear_marks();
        // Likewise a request: the `force-sync` annotation is picked up by the
        // operator on its next pass, so the secret isn't refreshed yet.
        let ok_message = if targets.len() == 1 {
            format!("refresh requested: {}", targets[0].0)
        } else {
            format!("refresh requested: {} {}", targets.len(), self.kind_plural)
        };
        self.spawn_patch_action(
            kind,
            targets,
            Patch::Merge(external_secret_refresh_patch(&now)),
            claim,
            ok_message,
            |name, _, e| format!("refresh {name} failed: {e}"),
        );
    }

    /// Refuse a mutating action in read-only mode: flashes a warning and
    /// returns true when the caller must bail out.
    pub(super) fn deny_readonly(&mut self) -> bool {
        if self.readonly {
            self.flash_warn("read-only mode — action disabled");
        }
        self.readonly
    }

    pub(super) fn flash_warn(&mut self, msg: &str) {
        self.flash = msg.to_string();
        self.flash_err = true;
        self.status_claim = None;
    }

    /// Set the status bar to a successful transient message and (re)start its
    /// expiry timer. Assigning `self.flash` directly still works — the tick
    /// notices by diffing — but only this path restarts the timer when the new
    /// text equals the old, so repeating an action inside the window re-shows
    /// its confirmation for the full [`FLASH_TTL`] instead of inheriting the
    /// first one's remaining time.
    pub(super) fn set_flash(&mut self, msg: impl Into<String>) {
        self.watch_error_flash = None;
        self.flash = msg.into();
        self.flash_err = false;
        self.flash_sticky = false;
        self.status_claim = None;
        self.flash_seen.clone_from(&self.flash);
        self.flash_since = std::time::Instant::now();
    }

    /// Put an asynchronous operation's progress on the shared status bar and
    /// return the claim its eventual result must present.
    pub(super) fn claim_status(&mut self, msg: impl Into<String>) -> StatusClaim {
        self.next_status_claim = self.next_status_claim.wrapping_add(1);
        let claim = StatusClaim(self.next_status_claim);
        let message = msg.into();
        self.set_flash(message.clone());
        self.status_claim = Some(ActiveStatusClaim {
            claim,
            text: message,
            pending: true,
        });
        claim
    }

    fn owns_status(&self, claim: StatusClaim) -> bool {
        self.status_claim
            .as_ref()
            .is_some_and(|owner| owner.claim == claim && self.flash == owner.text)
    }

    /// Replace the status owned by `claim`. A newer operation or any direct
    /// status assignment makes an old *success* a no-op; a failure always
    /// lands (see below).
    pub(super) fn set_claimed_status(
        &mut self,
        claim: StatusClaim,
        msg: impl Into<String>,
        err: bool,
    ) {
        let message = msg.into();
        let owns = self.owns_status(claim);
        if err {
            // A failure is never silently dropped. Even when the bar has no
            // room for it, `:debug` can still answer "did anything break?".
            self.last_action_error = Some(message.clone());
        }
        if owns {
            self.set_flash(message.clone());
            self.flash_err = err;
            self.status_claim = Some(ActiveStatusClaim {
                claim,
                text: message,
                pending: false,
            });
            return;
        }
        // A stale success is dropped — the operation the user started later
        // owns the bar. A stale *failure* may still borrow it while the owner
        // has nothing to show yet, since an unresolved `…` is not news anyone
        // misses; it never displaces the owner's finished result. Ownership
        // does not change hands, so the owner still reports when it lands.
        if err && self.flash.ends_with('…') {
            let owner = self.status_claim.take();
            self.set_flash(message.clone());
            self.flash_err = true;
            // `set_flash` drops the claim; hand it straight back against the
            // borrowed text so the owner still reports when it finishes.
            self.status_claim = owner.map(|mut owner| {
                owner.text = message;
                owner
            });
        }
    }

    /// Report a failed action that started before the view changed.
    /// Keep the current status claim so its action can still report its result.
    pub(super) fn report_stale_failure(&mut self, message: String) {
        self.last_action_error = Some(message.clone());
        if self.flash.is_empty() || self.flash.ends_with('…') {
            let owner = self.status_claim.take();
            self.set_flash(message.clone());
            self.flash_err = true;
            self.status_claim = owner.map(|mut owner| {
                owner.text = message;
                owner
            });
        }
    }

    /// Refresh a still-running operation's progress without giving up the
    /// claim its result has to present. Unlike [`Self::set_claimed_status`]
    /// the claim stays pending, so the operation still reports when it lands.
    ///
    /// `shown` is the text this operation last wrote, and it is what makes
    /// the refresh polite. [`Self::borrow_status`] leaves the claim in place
    /// while putting its own message on the bar — a watch error, a failed
    /// state write, a notification — so a caller that refreshed unconditionally
    /// would wipe that message within a sample or two of its arriving. A
    /// borrowed *error* is never cleared by [`Self::expire_flash`], so it
    /// holds the text for the rest of the operation — which is the intended
    /// order of importance: the bar keeps moving, only its number stops.
    /// Returns the text now on the bar, for the next refresh to check.
    pub(super) fn set_claimed_progress(
        &mut self,
        claim: StatusClaim,
        shown: &str,
        msg: impl Into<String>,
    ) -> String {
        // An empty bar is nobody's: a borrowed message that has expired
        // leaves one behind, and progress is welcome there again.
        if !self.owns_status(claim) || !(self.flash.is_empty() || self.flash == shown) {
            return shown.to_string();
        }
        let message = msg.into();
        self.set_flash(message.clone());
        self.status_claim = Some(ActiveStatusClaim {
            claim,
            text: message.clone(),
            pending: true,
        });
        message
    }

    /// Temporarily show a process/watch-level message without stealing an
    /// asynchronous operation's ownership. Its result can still replace the
    /// borrowed text when it arrives.
    pub(super) fn borrow_status(&mut self, msg: impl Into<String>, err: bool) {
        let mut owner = self.status_claim.take();
        let message = msg.into();
        self.set_flash(message.clone());
        self.flash_err = err;
        if let Some(owner) = &mut owner {
            owner.text = message;
        }
        self.status_claim = owner;
    }

    /// Update a recurring poll's status while retaining its claim for the next
    /// result. A successful poll clears an earlier warning but leaves an empty,
    /// pending claim so a later incomplete poll can surface its warning.
    pub(super) fn set_recurring_status(&mut self, claim: StatusClaim, warn: Option<String>) {
        if !self.owns_status(claim) {
            return;
        }
        let (message, err) = match warn {
            Some(message) => (message, true),
            None => (String::new(), false),
        };
        self.set_flash(message.clone());
        self.flash_err = err;
        self.status_claim = Some(ActiveStatusClaim {
            claim,
            text: message,
            pending: true,
        });
    }

    /// Clear a completed operation's progress only while it still owns the
    /// bar. Its document/result may still be applied after ownership moves.
    pub(super) fn clear_claimed_status(&mut self, claim: StatusClaim) {
        if self.owns_status(claim) {
            self.status_claim = None;
            // A stale action failure may borrow this operation's progress
            // flash. Completing a report must relinquish its claim without
            // erasing that sticky failure from the bar.
            if self.flash_err {
                return;
            }
            self.flash.clear();
            self.flash_seen.clear();
            self.flash_sticky = false;
        }
    }

    /// Take an in-flight progress message off the bar when its generation is
    /// abandoned. The trailing `…` is the same progress convention
    /// [`App::expire_flash`] reads. Normal completions use their operation
    /// token through [`Self::clear_claimed_status`] instead.
    pub(super) fn clear_progress_flash(&mut self) {
        if self.flash.ends_with('…') {
            self.flash.clear();
            self.flash_err = false;
        }
        self.status_claim = None;
    }

    /// Auto-clear a *finished* transient flash [`FLASH_TTL`] after it last
    /// changed. Called from the main loop's 1s tick; detects a change by
    /// diffing against `flash_seen` rather than requiring every
    /// `self.flash = …` call site to also touch a timestamp.
    ///
    /// Three kinds of message are exempt. Errors stay until the next action
    /// replaces them — a failed delete that erases itself while you're away
    /// from the terminal leaves no trace that anything broke. The welcome hint
    /// is sticky. And an in-flight progress message must outlive its own
    /// operation: a drain or a bulk delete easily runs past the window, and
    /// blanking it mid-flight would read as "nothing is happening". Those all
    /// end in `…` by convention, which is what marks them here.
    pub fn expire_flash(&mut self) {
        if self.flash != self.flash_seen {
            self.status_claim = None;
            self.flash_seen.clone_from(&self.flash);
            self.flash_since = std::time::Instant::now();
            self.flash_sticky = false;
            return;
        }
        if !self.flash.is_empty()
            && !self.flash_err
            && !self.flash_sticky
            && !self.flash.ends_with('…')
            && self.flash_since.elapsed() >= FLASH_TTL
        {
            let pending = self
                .status_claim
                .as_ref()
                .is_some_and(|owner| owner.pending && self.flash == owner.text);
            self.flash.clear();
            self.flash_seen.clear();
            if pending {
                if let Some(owner) = &mut self.status_claim {
                    owner.text.clear();
                }
            } else {
                self.status_claim = None;
            }
        }
    }

    pub(super) fn kubectl_resource(&self) -> String {
        match &self.kind {
            Some(kind) if !kind.ar.group.is_empty() => {
                format!("{}.{}.{}", kind.ar.plural, kind.ar.version, kind.ar.group)
            }
            _ => self.kind_plural.clone(),
        }
    }

    /// Base argv for a `kubectl` shell-out, pinned to the active context so it
    /// can't target a different cluster than the one we're viewing.
    pub(super) fn kubectl_base(&self) -> Vec<String> {
        let mut argv = vec!["kubectl".to_string()];
        if let Some(ctx) = self.cluster.kubectl_context() {
            argv.push("--context".to_string());
            argv.push(ctx.to_string());
        }
        argv
    }

    /// Base argv for a `helm` shell-out, pinned to the active context exactly
    /// like [`Self::kubectl_base`]. Rollback and uninstall are the only two
    /// Helm actions sofka can't do natively (see `crate::helm`) — Helm's own
    /// three-way-merge apply/delete logic is delegated to the real `helm`
    /// binary rather than reimplemented.
    pub(super) fn helm_base(&self) -> Vec<String> {
        let mut argv = vec!["helm".to_string()];
        if let Some(ctx) = self.cluster.kubectl_context() {
            argv.push("--kube-context".to_string());
            argv.push(ctx.to_string());
        }
        argv
    }

    /// Roll back the selected revision's release to it (k9s: `r` in the
    /// History view). Only ever acts on the single selected row — rolling
    /// back is not a bulk action.
    pub(super) fn request_helm_rollback(&mut self) {
        if self.deny_readonly() {
            return;
        }
        if self.kind_plural != "helmhistory" {
            self.flash_warn("rollback applies to a Helm release's revision history");
            return;
        }
        let Some(obj) = self.selected_ref() else {
            return;
        };
        let Some(name) = crate::helm::release_name(obj).map(str::to_string) else {
            self.flash_warn("not a Helm release secret");
            return;
        };
        let Some(revision) = crate::helm::revision(obj) else {
            self.flash_warn("could not determine this revision's number");
            return;
        };
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let targets = [(name.clone(), ns.clone())];
        let Some(level) = self.guard("rollback", "helm", &targets, ConfirmLevel::Plain) else {
            return;
        };
        let label = format!("Roll back {name} in {ns} to revision {revision}?");
        self.begin_guarded(
            ConfirmAction::HelmRollback {
                ns,
                name: name.clone(),
                revision: revision.to_string(),
            },
            label,
            level,
            name,
        );
    }

    pub(super) fn do_helm_rollback(&mut self, ns: String, name: String, revision: String) {
        self.note_action(
            format!("helm rollback to {revision}"),
            format!("{name} in {ns}"),
        );
        let mut argv = self.helm_base();
        argv.extend([
            "rollback".to_string(),
            name.clone(),
            revision.clone(),
            "-n".to_string(),
            ns,
        ]);
        let claim = self.claim_status(format!("rolling back {name} to revision {revision}…"));
        let runner = self.helm_runner.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        // No manual re-watch on success: the live `secrets` watch backing the
        // helm/helmhistory view picks up the new revision Secret on its own.
        tokio::spawn(async move {
            match runner(argv).await {
                Ok(_) => {
                    let _ = tx
                        .send(Msg::Flash {
                            generation: genr,
                            claim,
                            message: format!("rolled back {name} to revision {revision}"),
                            err: false,
                        })
                        .await;
                }
                Err(e) => {
                    let _ = tx
                        .send(Msg::Flash {
                            generation: genr,
                            claim,
                            message: format!("helm rollback {name} failed: {e}"),
                            err: true,
                        })
                        .await;
                }
            }
        });
    }

    /// Uninstall the selected (or marked) Helm release(s) (k9s: `ctrl-d` /
    /// Delete on the release list or its history).
    pub(super) fn request_helm_uninstall(&mut self) {
        if self.deny_readonly() {
            return;
        }
        let targets = self.helm_action_targets();
        if targets.is_empty() {
            return;
        }
        let Some(level) = self.guard("delete", "helm", &targets, ConfirmLevel::Plain) else {
            return;
        };
        let label = if targets.len() == 1 {
            format!(
                "Uninstall Helm release {} in {}? This deletes all its resources.",
                targets[0].0, targets[0].1
            )
        } else {
            format!(
                "Uninstall {} Helm releases? This deletes all their resources.",
                targets.len()
            )
        };
        let name_hint = if targets.len() == 1 {
            targets[0].0.clone()
        } else {
            targets.len().to_string()
        };
        self.begin_guarded(
            ConfirmAction::HelmUninstall { targets },
            label,
            level,
            name_hint,
        );
    }

    pub(super) fn do_helm_uninstall(&mut self, targets: Vec<(String, String)>) {
        let label = match targets.as_slice() {
            [(name, ns)] => format!("{name} in {ns}"),
            many => format!("{} Helm releases", many.len()),
        };
        self.note_action("helm uninstall", label);
        let progress = if targets.len() == 1 {
            format!("uninstalling {}…", targets[0].0)
        } else {
            format!("uninstalling {} Helm releases…", targets.len())
        };
        let claim = self.claim_status(progress);
        let done_label = if targets.len() == 1 {
            format!("uninstalled {}", targets[0].0)
        } else {
            format!("uninstalled {} Helm releases", targets.len())
        };
        let helm_base = self.helm_base();
        let runner = self.helm_runner.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let mut errors = Vec::new();
            for (name, ns) in targets {
                let mut argv = helm_base.clone();
                argv.extend(["uninstall".to_string(), name.clone(), "-n".to_string(), ns]);
                if let Err(e) = runner(argv).await {
                    errors.push(format!("helm uninstall {name} failed: {e}"));
                }
            }
            let err = !errors.is_empty();
            let message = if err { errors.join("; ") } else { done_label };
            let _ = tx
                .send(Msg::Flash {
                    generation: genr,
                    claim,
                    message,
                    err,
                })
                .await;
        });
    }
}

/// Mint a unique DNS-1123 container name for a `kubectl debug node/<node>`
/// session so `:debug-clean` only deletes debugger pods sofka created.
fn node_debug_container_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    format!("sofka-dbg-{pid:x}-{ts:x}-{n:x}")
}

/// Build the `kubectl port-forward` target string for a resource kind.
/// Uses kubectl's documented short-name syntax: `pod/name`, `svc/name`,
/// `deploy/name`, etc. Saved forwards use the same spelling.
pub(super) fn forward_target(kind_plural: &str, name: &str) -> String {
    let prefix = match kind_plural {
        "pods" => "pod",
        "services" => "svc",
        other => other.trim_end_matches('s'),
    };
    format!("{prefix}/{name}")
}

enum LocalPort {
    Available,
    InUse,
    Unbindable(std::io::Error),
}

/// Test-bind `port` on both loopback addresses, as `kubectl port-forward`
/// does: the port is usable when either address binds.
fn probe_local_port(
    bind: &dyn Fn(std::net::IpAddr, u16) -> std::io::Result<()>,
    port: u16,
) -> LocalPort {
    let mut in_use = false;
    let mut last_error = None;
    for address in [
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
    ] {
        match bind(address, port) {
            Ok(()) => return LocalPort::Available,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => in_use = true,
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) if !in_use => LocalPort::Unbindable(error),
        _ => LocalPort::InUse,
    }
}

/// Collect declared ports from a Service manifest as `"port:port  (name)"` labels.
/// Only TCP ports are included — `kubectl port-forward` doesn't support UDP/SCTP.
fn service_port_labels(data: &Value) -> Vec<String> {
    let Some(ports) = data.pointer("/spec/ports").and_then(Value::as_array) else {
        return Vec::new();
    };
    ports
        .iter()
        .filter(|p| is_tcp(p, "protocol"))
        .filter_map(|p| {
            let port = p.get("port")?.as_i64()?;
            let name = p.get("name").and_then(Value::as_str).unwrap_or("");
            Some(port_label(port, &[("", name)]))
        })
        .collect()
}

/// Collect declared container ports from a Pod manifest as
/// `"port:port  (container/portname)"` labels. Scans regular, init, and
/// ephemeral containers. Init and ephemeral containers that have already
/// terminated are skipped — their ports are no longer listening. Only TCP
/// ports are included — `kubectl port-forward` doesn't support UDP/SCTP.
fn pod_port_labels(data: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for (path, status_path) in [
        ("/spec/containers", None),
        (
            "/spec/initContainers",
            Some("/status/initContainerStatuses"),
        ),
        (
            "/spec/ephemeralContainers",
            Some("/status/ephemeralContainerStatuses"),
        ),
    ] {
        let Some(containers) = data.pointer(path).and_then(Value::as_array) else {
            continue;
        };
        for c in containers {
            let cname = c.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(sp) = status_path
                && container_terminated(data, sp, cname)
            {
                continue;
            }
            let Some(ports) = c.pointer("/ports").and_then(Value::as_array) else {
                continue;
            };
            for p in ports {
                if !is_tcp(p, "protocol") {
                    continue;
                }
                let Some(port) = p.get("containerPort").and_then(Value::as_i64) else {
                    continue;
                };
                let pname = p.get("name").and_then(Value::as_str).unwrap_or("");
                out.push(port_label(port, &[(cname, pname)]));
            }
        }
    }
    out
}

/// Whether a port entry is TCP. Absent protocol defaults to TCP (the API
/// default), so only explicit non-TCP values are excluded.
fn is_tcp(port: &Value, key: &str) -> bool {
    match port.get(key).and_then(Value::as_str) {
        Some(proto) => proto == "TCP",
        None => true,
    }
}

/// Whether the named container in `status_path` has a `terminated` state.
fn container_terminated(data: &Value, status_path: &str, name: &str) -> bool {
    let Some(statuses) = data.pointer(status_path).and_then(Value::as_array) else {
        return false;
    };
    statuses.iter().any(|s| {
        s.get("name").and_then(Value::as_str) == Some(name)
            && s.pointer("/state/terminated").is_some()
    })
}

/// Build a `"port:port"` label, appending `"  (qualifiers)"` joined by `/`
/// when any qualifier is non-empty.
fn port_label(port: i64, qualifiers: &[(&str, &str)]) -> String {
    let mut s = format!("{port}:{port}");
    let parts: Vec<&str> = qualifiers
        .iter()
        .flat_map(|&(k, v)| [k, v].into_iter().filter(|s| !s.is_empty()))
        .collect();
    if !parts.is_empty() {
        s.push_str("  (");
        s.push_str(&parts.join("/"));
        s.push(')');
    }
    s
}
/// Run a `helm` subprocess to completion, following the same
/// missing-binary/non-zero-exit handling as `describe()`'s `kubectl` shell-out.
pub(super) async fn run_helm(argv: Vec<String>) -> std::result::Result<(), String> {
    match tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .await
    {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(err.lines().next().unwrap_or("error").to_string())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err("helm not found on PATH".to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

const MAX_SAVE_TITLE_BYTES: usize = 200;

/// Saves can hold Secret values, so the file is private to this user, and a
/// name already taken (the same title saved within one second) gets a `-N`
/// suffix instead of being overwritten.
pub(super) fn write_saved(
    save_dir: Option<&str>,
    stem: &str,
    ext: &str,
    text: &str,
) -> Result<std::path::PathBuf, String> {
    let dir = crate::config::save_dir(save_dir)?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    for n in 1..=100 {
        let name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem}-{n}.{ext}")
        };
        let path = dir.join(name);
        match super::secret_edit::create_private(&path, text) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err(format!("no free file name for {stem}.{ext}"))
}
