use super::*;

pub(crate) struct PluginActivity {
    pub visible: bool,
    pub started: std::time::Instant,
    pub finished: Option<Duration>,
    pub receiver: tokio::sync::watch::Receiver<Arc<crate::plugins::activity::Snapshot>>,
    pub view: Scrollable,
    pub follow: bool,
    pub dropped: usize,
    pub result: Option<(String, Vec<String>)>,
}

impl PluginActivity {
    pub fn refresh(&mut self) {
        let snapshot = self.receiver.borrow_and_update().clone();
        self.view.scroll = self
            .view
            .scroll
            .saturating_sub(snapshot.dropped.saturating_sub(self.dropped));
        self.dropped = snapshot.dropped;
        self.view.replace_lines(snapshot.lines.clone());
        if self.follow {
            self.view.scroll_to_bottom();
        }
    }
}

/// The input form for a plugin command started without arguments.
pub(crate) struct PluginForm {
    pub plugin: crate::config::Plugin,
    pub fields: Vec<PluginFormField>,
    pub focus: usize,
}

pub(crate) struct PluginFormField {
    pub name: String,
    pub value: String,
    pub error: Option<String>,
}

impl PluginForm {
    pub(crate) fn new(plugin: crate::config::Plugin) -> Self {
        let fields = plugin
            .inputs
            .iter()
            .map(|(name, spec)| PluginFormField {
                name: name.clone(),
                value: spec.default.clone().unwrap_or_default(),
                error: None,
            })
            .collect();
        Self {
            plugin,
            fields,
            focus: 0,
        }
    }

    pub fn spec(&self, field: usize) -> &crate::plugins::Input {
        &self.plugin.inputs[&self.fields[field].name]
    }

    /// The values a field cycles through, or `None` for a typed field.
    pub fn options(&self, field: usize) -> Option<Vec<String>> {
        let spec = self.spec(field);
        if !spec.choices.is_empty() {
            Some(spec.choices.clone())
        } else if spec.kind == "boolean" {
            Some(vec!["true".into(), "false".into()])
        } else {
            None
        }
    }

    fn cycle(&mut self, forward: bool) {
        let Some(options) = self.options(self.focus) else {
            return;
        };
        let field = &mut self.fields[self.focus];
        let next = match options.iter().position(|o| *o == field.value) {
            Some(i) if forward => (i + 1) % options.len(),
            Some(i) => (i + options.len() - 1) % options.len(),
            None if forward => 0,
            None => options.len() - 1,
        };
        field.value = options[next].clone();
        field.error = None;
    }

    /// Validate every field, recording each error on its field.
    fn values(&mut self) -> Option<std::collections::BTreeMap<String, String>> {
        let mut values = std::collections::BTreeMap::new();
        for i in 0..self.fields.len() {
            let spec = self.spec(i);
            let value = &self.fields[i].value;
            // An empty field for an input without a default is still missing.
            let error = if value.is_empty() && spec.default.is_none() {
                Some("required".into())
            } else {
                spec.validate(value).err()
            };
            let field = &mut self.fields[i];
            field.error = error;
            values.insert(field.name.clone(), field.value.clone());
        }
        if let Some(i) = self.fields.iter().position(|f| f.error.is_some()) {
            self.focus = i;
            return None;
        }
        Some(values)
    }
}

impl App {
    fn open_plugin_form(&mut self, plugin: crate::config::Plugin) {
        self.plugin_form = Some(PluginForm::new(plugin));
        self.mode = Mode::PluginForm;
    }

    pub(super) fn key_plugin_form(&mut self, key: KeyInput) {
        let Some(form) = self.plugin_form.as_mut() else {
            self.mode = self.overlay_return();
            return;
        };
        let count = form.fields.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) => {
                self.plugin_form = None;
                self.mode = self.overlay_return();
            }
            (Some(Action::Accept), _) => {
                let Some(inputs) = form.values() else {
                    return;
                };
                let plugin = self.plugin_form.take().unwrap().plugin;
                self.mode = self.overlay_return();
                self.start_plugin(plugin, inputs);
            }
            (Some(Action::Down), _) => form.focus = (form.focus + 1) % count,
            (Some(Action::Up), _) => form.focus = (form.focus + count - 1) % count,
            (Some(Action::Right), _) => form.cycle(true),
            (Some(Action::Left), _) => form.cycle(false),
            _ if form.options(form.focus).is_some() => {}
            (action, code) => {
                let field = &mut form.fields[form.focus];
                match (action, code) {
                    (Some(Action::ClearLine | Action::DeleteWord), _) => field.value.clear(),
                    (Some(Action::Backspace), _) => {
                        field.value.pop();
                    }
                    (_, KeyCode::Char(c))
                        if !c.is_whitespace()
                            && !key
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                            && field.value.len() < 256 =>
                    {
                        field.value.push(c)
                    }
                    _ => return,
                }
                field.error = None;
            }
        }
    }

    /// Run a config-defined plugin bound to `c` if it applies to the current
    /// kind. Blocked in read-only mode: plugins shell out to arbitrary
    /// commands, so we can't know they won't mutate the cluster. Returns
    /// whether a plugin matched (so the caller can stop treating the event as
    /// an unhandled key).
    pub(super) fn try_plugin_key(&mut self, key: KeyEvent) -> bool {
        let Some(plugin) = self
            .plugins
            .iter()
            .find(|p| {
                crate::keys::KeyChord::parse(&p.key).is_ok_and(|chord| chord.matches(&key))
                    && (p.scopes.is_empty() || p.scopes.iter().any(|s| s == &self.kind_plural))
            })
            .cloned()
        else {
            return false;
        };
        self.run_plugin(plugin, "");
        true
    }

    /// Resolve placeholders, then run the plugin — after a confirmation prompt
    /// when it's marked `confirm`/`dangerous`.
    pub(super) fn run_plugin(&mut self, plugin: crate::config::Plugin, arguments: &str) {
        // `:ns-resources` and `:api-resources` rows are kinds, not objects a plugin could act on.
        if self.ns_resources_active() && plugin.target.as_deref() != Some("context") {
            self.flash_warn(&format!(
                "plugin '{}' acts on objects; ns-resources rows are kinds",
                plugin.name
            ));
            return;
        }
        if self.api_resources_active() && plugin.target.as_deref() != Some("context") {
            self.flash_warn(&format!(
                "plugin '{}' acts on objects; api-resources rows are kinds",
                plugin.name
            ));
            return;
        }
        if let Err(e) = crate::plugins::available(&plugin) {
            self.flash_warn(&e);
            return;
        }
        // A mutating plugin (the default) is blocked in read-only mode; one
        // explicitly declared read-only stays available.
        if (plugin.mutating.unwrap_or(true) || plugin.network_load) && self.readonly {
            let reason = if plugin.network_load {
                "generates network load"
            } else {
                "may mutate (set mutating = false to allow)"
            };
            self.flash_warn(&format!(
                "read-only mode — plugin '{}' {reason}",
                plugin.name
            ));
            return;
        }
        if arguments.trim().is_empty() && crate::plugins::needs_form(&plugin) {
            if plugin.target.as_deref() != Some("context") && self.action_targets().is_empty() {
                self.flash_warn("no selection for plugin");
                return;
            }
            self.open_plugin_form(plugin);
            return;
        }
        let inputs = match crate::plugins::inputs(&plugin, arguments) {
            Ok(inputs) => inputs,
            Err(e) => {
                self.flash_warn(&e);
                return;
            }
        };
        self.start_plugin(plugin, inputs);
    }

    /// Run a plugin with validated input values.
    fn start_plugin(
        &mut self,
        plugin: crate::config::Plugin,
        inputs: std::collections::BTreeMap<String, String>,
    ) {
        let mutating = plugin.mutating.unwrap_or(true) || plugin.network_load;
        if mutating && self.readonly {
            let reason = if plugin.network_load {
                "generates network load"
            } else {
                "may mutate (set mutating = false to allow)"
            };
            self.flash_warn(&format!(
                "read-only mode — plugin '{}' {reason}",
                plugin.name
            ));
            return;
        }
        let mode = match plugin.output.as_deref() {
            Some("popup") => PluginMode::Popup,
            Some("report") => PluginMode::Report,
            Some("background") => PluginMode::Background,
            _ => PluginMode::Terminal,
        };
        let timeout = plugin
            .timeout
            .as_deref()
            .and_then(|t| crate::providers::parse_lookback(t).ok())
            .unwrap_or(30)
            .max(1) as u64;

        // Marked rows drive a bulk run; otherwise the single selection.
        let targets = if plugin.target.as_deref() == Some("context") {
            if self.namespace_is_pattern() {
                self.flash_warn("select one namespace or all namespaces for a context plugin");
                return;
            }
            vec![(String::new(), self.namespace.clone())]
        } else {
            self.action_targets()
        };
        if targets.is_empty() {
            self.flash_warn("no selection for plugin");
            return;
        }
        // An interactive terminal command can't compose over a marked set:
        // refuse rather than surprise the user by running on just one row.
        if mode == PluginMode::Terminal && targets.len() > 1 {
            self.flash_warn(&format!(
                "'{}': a marked set needs output = popup or background",
                plugin.name
            ));
            return;
        }

        let ctx = self.cluster.context.clone();
        let cluster = self.cluster.cluster_name.clone();
        let res = self.kind_plural.clone();
        let filter = self.filter.clone();
        let skin =
            crate::theme::canonical_skin_name(self.active_skin.as_deref().unwrap_or_default());
        let (group, version, kind) = self
            .kind
            .as_ref()
            .map(|k| (k.ar.group.clone(), k.ar.version.clone(), k.ar.kind.clone()))
            .unwrap_or_default();

        // One (label, argv) job per target. Placeholders are substituted as
        // whole arguments — never spliced into a shell string. `$NAMESPACE`
        // before `$NS`/`$NAME` so the longer token wins.
        let remote = if let Some(port) = &plugin.port_forward {
            match crate::plugins::input_arg(port, &inputs).parse::<u16>() {
                Ok(n) if n > 0 => Some(n),
                _ => {
                    self.flash_warn("port_forward must resolve to a port from 1 to 65535");
                    return;
                }
            }
        } else {
            None
        };
        if remote.is_some() && !matches!(res.as_str(), "pods" | "services") {
            self.flash_warn("plugin port-forward requires a pod or service");
            return;
        }
        let jobs: Vec<crate::plugins::Job> = targets
            .iter()
            .map(|(name, ns)| {
                let subst = |s: &str| {
                    // Inputs are literal argv values, never re-expanded as context placeholders.
                    if s.starts_with("${input.") {
                        return crate::plugins::input_arg(s, &inputs);
                    }
                    crate::plugins::replace_placeholders(
                        s,
                        &[
                            ("$NAMESPACE", ns),
                            ("$NS", ns),
                            ("$NAME", name),
                            ("$CONTEXT", &ctx),
                            ("$CLUSTER", &cluster),
                            ("$RESOURCE", &res),
                            ("$GROUP", &group),
                            ("$VERSION", &version),
                            ("$KIND", &kind),
                            ("$FILTER", &filter),
                            ("$SKIN", skin),
                        ],
                    )
                };
                let mut argv = if plugin.shell {
                    vec![
                        "sh".into(),
                        "-c".into(),
                        plugin.command.clone(),
                        "sofka".into(),
                    ]
                } else {
                    vec![if plugin.package_dir.is_some() || plugin.bundled {
                        plugin.command.clone()
                    } else {
                        subst(&plugin.command)
                    }]
                };
                argv.extend(plugin.args.iter().map(|a| subst(a)));
                if plugin.bundled && self.cluster.no_tls_resumption {
                    argv.push("--no-tls-resumption".into());
                }
                if plugin.bundled && self.cluster.allow_v1_client_cert {
                    argv.push("--allow-v1-client-cert".into());
                }
                let object = if (plugin.package_dir.is_some() || plugin.bundled)
                    && plugin.target.as_deref() != Some("context")
                {
                    let key = if ns.is_empty() {
                        name.clone()
                    } else {
                        format!("{ns}/{name}")
                    };
                    self.store.shared(&key)
                } else {
                    None
                };
                let speaks_protocol = plugin.package_dir.is_some() || plugin.bundled;
                let request = speaks_protocol.then(|| {
                    let mut request = serde_json::json!({
                        "schema_version": 1, "context": self.cluster.kubectl_context(),
                        "cluster": cluster, "namespace": ns, "resource": res,
                        "name": name, "filter": filter, "inputs": inputs, "forward": null
                    });
                    if object.is_none() {
                        request["object"] = Value::Null;
                    }
                    request
                });
                let forward = remote.map(|remote| {
                    let target = format!("{}/{name}", if res == "pods" { "pod" } else { "svc" });
                    let local = self.port_forwards.iter().find_map(|pf| {
                        let same = pf.target == target || (res == "pods" && pf.target == *name);
                        if pf.context != self.cluster.context
                            || pf.cluster_url != self.cluster.cluster_url
                            || pf.ns != *ns
                            || !same
                            || pf.state().is_error()
                        {
                            return None;
                        }
                        let (l, r) = pf.ports.split_once(':').unwrap_or((&pf.ports, &pf.ports));
                        if r.parse::<u16>().ok() != Some(remote) {
                            return None;
                        }
                        l.parse::<u16>()
                            .ok()
                            .filter(|p| *p > 0)
                            .or_else(|| Some(pf.local_port()).filter(|p| *p > 0))
                    });
                    let resolved_ns = if ns.is_empty() {
                        if self.cluster.default_namespace.is_empty() {
                            "default".to_string()
                        } else {
                            self.cluster.default_namespace.clone()
                        }
                    } else {
                        ns.clone()
                    };
                    crate::plugins::Forward {
                        backend: std::sync::Arc::new(
                            crate::k8s::portforward::KubeBackend::from_watch(
                                self.pf_client.subscribe(),
                            ),
                        ),
                        namespace: resolved_ns,
                        target,
                        remote,
                        local,
                    }
                });
                crate::plugins::Job {
                    label: name.clone(),
                    namespace: ns.clone(),
                    argv,
                    directory: plugin.package_dir.clone(),
                    request,
                    object,
                    forward,
                }
            })
            .collect();

        let base = if plugin.confirm || plugin.dangerous || plugin.network_load {
            guardrails::ConfirmLevel::Plain
        } else {
            guardrails::ConfirmLevel::None
        };
        let action_name = format!(
            "plugin:{}",
            plugin.palette.as_deref().unwrap_or(&plugin.name)
        );
        let all_namespaces =
            plugin.target.as_deref() == Some("context") && self.namespace.is_empty();
        let Some(level) = self.guard_scope(&action_name, &res, &targets, base, all_namespaces)
        else {
            return;
        };
        let arg_offset = if plugin.shell { 4 } else { 1 };
        let preview_argv: Vec<String> = jobs[0]
            .argv
            .iter()
            .enumerate()
            .map(|(idx, value)| {
                if let Some(raw) = idx.checked_sub(arg_offset).and_then(|i| plugin.args.get(i))
                    && let Some(key) = raw
                        .strip_prefix("${input.")
                        .and_then(|s| s.strip_suffix('}'))
                    && crate::redact::is_credential_key(key)
                {
                    crate::redact::REDACTED.to_string()
                } else {
                    value.clone()
                }
            })
            .collect();
        let cmd = truncate_cmd(&preview_argv);
        let input_preview = inputs
            .iter()
            .map(|(k, v)| {
                if crate::redact::is_credential_key(k) {
                    format!("{k}={}", crate::redact::REDACTED)
                } else {
                    format!("{k}={v}")
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let scope = format!(
            "context={ctx} namespace={}",
            if self.namespace.is_empty() {
                "all"
            } else {
                &self.namespace
            }
        );
        let forward_preview = remote
            .map(|port| format!(" port-forward={res}/{}:{port}", targets[0].0))
            .unwrap_or_default();
        let cmd = format!("{scope}{forward_preview} {cmd} {input_preview}");
        let head = format!("Run plugin '{}' on {} target(s)?", plugin.name, jobs.len());
        let label = if plugin.dangerous || plugin.network_load {
            format!("⚠ {head} (dangerous)  {cmd}")
        } else {
            format!("{head}  {cmd}")
        };
        let hint = if plugin.target.as_deref() == Some("context") {
            ctx.clone()
        } else if targets.len() == 1 {
            targets[0].0.clone()
        } else {
            targets.len().to_string()
        };
        self.begin_guarded(
            ConfirmAction::Plugin {
                jobs,
                name: plugin.name,
                mode,
                timeout,
                mutating,
            },
            label,
            level,
            hint,
        );
    }

    /// Dispatch resolved plugin jobs (one per target) by output mode.
    pub(super) fn launch_plugin(
        &mut self,
        jobs: Vec<crate::plugins::Job>,
        name: String,
        mode: PluginMode,
        timeout: u64,
    ) {
        if jobs.is_empty() {
            return;
        }
        let n = jobs.len();
        self.note_action(
            format!("plugin: {name}"),
            if n == 1 {
                "1 target".to_string()
            } else {
                format!("{n} targets")
            },
        );
        match mode {
            PluginMode::Terminal => {
                // Terminal runs are single (enforced in run_plugin).
                let argv = jobs
                    .into_iter()
                    .next()
                    .map(|job| job.argv)
                    .unwrap_or_default();
                if argv.is_empty() {
                    return;
                }
                self.stop_plugins();
                self.flash = format!("plugin: {name}");
                self.flash_err = false;
                self.pending = Some(Suspend::Shell(argv));
            }
            PluginMode::Popup | PluginMode::Report => {
                self.set_return_mode();
                let toggle = self.keymap.label(self.key_scope(), Action::PluginActivity);
                let claim = self.claim_status(format!(
                    "{} · {toggle} activity",
                    plugin_flash(&name, n, "")
                ));
                self.spawn_plugin(jobs, format!("{name} — output"), mode, timeout, claim);
            }
            PluginMode::Background => {
                let claim = self.claim_status(plugin_flash(&name, n, " (background)"));
                self.spawn_plugin(jobs, name, mode, timeout, claim);
            }
        }
    }

    /// Run every job off-thread with a per-job timeout, bounded output capture,
    /// and bounded concurrency, then report back via [`Msg`]. A hung command
    /// can't freeze the UI — the timeout aborts it — and the aggregated result
    /// is generation-gated like every other stream. For a bulk run this is
    /// where partial failures are counted.
    fn spawn_plugin(
        &mut self,
        jobs: Vec<crate::plugins::Job>,
        title: String,
        mode: PluginMode,
        timeout: u64,
        claim: StatusClaim,
    ) {
        let tx = self.tx.clone();
        let genr = self.generation;
        self.stop_plugins();
        let run = self.plugin_run;
        self.plugin_claim = Some(claim);
        let activity = if matches!(mode, PluginMode::Popup | PluginMode::Report) {
            let (activity, receiver) = crate::plugins::activity::Activity::new();
            self.plugin_activity = Some(PluginActivity {
                visible: true,
                started: std::time::Instant::now(),
                finished: None,
                receiver,
                view: Scrollable::doc(title.clone(), Vec::new()),
                follow: true,
                dropped: 0,
                result: None,
            });
            Some(activity)
        } else {
            None
        };
        self.plugin_task = Some(crate::plugins::Task(tokio::spawn(async move {
            let dur = Duration::from_secs(timeout);
            // Bounded concurrency, results in the marked order.
            let total = jobs.len();
            let mut results =
                futures_util::stream::iter(jobs.into_iter().enumerate().map(|(id, job)| {
                    let activity = activity.as_ref().map(|activity| activity.for_stream(id));
                    async move {
                        let label = job.label.clone();
                        let progress = activity.map(|activity| {
                            (
                                activity,
                                if total > 1 {
                                    if job.namespace.is_empty() {
                                        label.clone()
                                    } else {
                                        format!("{}/{label}", job.namespace)
                                    }
                                } else {
                                    String::new()
                                },
                            )
                        });
                        let out = tokio::time::timeout(
                            dur,
                            crate::plugins::execute_with_activity(job, progress),
                        )
                        .await;
                        (label, out)
                    }
                }))
                .buffered(8);
            let mut lines = crate::plugins::Lines::default();
            let mut failures = crate::plugins::Lines::default();
            let mut failed = 0;
            let mut action = None;
            while let Some((label, outcome)) = results.next().await {
                let (ok, block, reason, requested_action) =
                    reduce_plugin_outcome(timeout, outcome, mode == PluginMode::Report);
                action = action.or(requested_action);
                if !ok {
                    failed += 1;
                    failures.push(format!("{label}: {reason}"));
                }
                if total > 1 {
                    lines.push(format!("== {label} =="));
                }
                lines.extend(block);
            }
            let msg = match mode {
                PluginMode::Popup | PluginMode::Report => Msg::PluginOutput {
                    run,
                    generation: genr,
                    claim,
                    title,
                    lines: lines.finish(),
                    action: action.filter(|_| failed == 0),
                    warn: (failed > 0).then(|| format!("{failed} of {total} failed")),
                },
                _ => Msg::PluginBulkDone {
                    run,
                    generation: genr,
                    claim,
                    name: title,
                    ok: total - failed,
                    failed: failures.finish(),
                },
            };
            let _ = tx.send(msg).await;
        })));
    }

    pub(super) fn toggle_plugin_activity(&mut self) {
        if let Some(activity) = &mut self.plugin_activity {
            activity.visible = !activity.visible;
        } else {
            self.flash_warn("no plugin activity");
        }
    }

    pub(super) fn open_plugin_activity(&mut self) {
        if let Some(activity) = &mut self.plugin_activity {
            if let Some((title, lines)) = &activity.result {
                let result = Scrollable::doc(title.clone(), lines.clone());
                activity.visible = false;
                self.stop_resource_refresh();
                self.clear_document_source();
                self.detail = Scrollable {
                    wrap: self.detail.wrap,
                    ..result
                };
                self.mode = Mode::Detail;
                // Opening the retained document is not navigation cancellation.
                self.plugin_run = self.plugin_run.wrapping_add(1);
            } else {
                activity.visible = true;
            }
        } else {
            self.flash_warn("no plugin activity");
        }
    }

    pub(super) fn key_plugin_activity(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Enter
            && self
                .plugin_activity
                .as_ref()
                .is_some_and(|a| a.result.is_some())
        {
            self.open_plugin_activity();
            return;
        }
        if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
            if self.plugin_task.is_none() {
                return;
            }
            self.plugin_task = None;
            self.plugin_run = self.plugin_run.wrapping_add(1);
            if let Some(claim) = self.plugin_claim.take() {
                self.set_claimed_status(claim, "plugin cancelled", true);
            }
            if let Some(activity) = &mut self.plugin_activity {
                activity.finished = Some(activity.started.elapsed());
                activity.view.title = "Plugin cancelled — diagnostics".into();
            }
            return;
        }
        let Some(activity) = &mut self.plugin_activity else {
            return;
        };
        activity.refresh();
        match key.code {
            KeyCode::Esc => activity.visible = false,
            KeyCode::Up | KeyCode::Char('k') => {
                activity.follow = false;
                activity.view.scroll_by(-1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                activity.follow = false;
                activity.view.scroll_by(1);
            }
            KeyCode::PageUp => {
                activity.follow = false;
                activity.view.scroll_by(-10);
            }
            KeyCode::PageDown => {
                activity.follow = false;
                activity.view.scroll_by(10);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                activity.follow = false;
                activity.view.scroll = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                activity.follow = true;
                activity.view.scroll_to_bottom();
            }
            KeyCode::Left | KeyCode::Char('h') => activity.view.scroll_h(-4),
            KeyCode::Right | KeyCode::Char('l') => activity.view.scroll_h(4),
            KeyCode::Char(':') => {
                activity.visible = false;
                if self.mode != Mode::Command {
                    self.open_palette();
                }
            }
            _ => {}
        }
    }

    pub fn plugin_activity_visible(&self) -> bool {
        self.plugin_activity
            .as_ref()
            .is_some_and(|activity| activity.visible)
    }

    pub(super) fn stop_plugins(&mut self) {
        self.plugin_task = None;
        self.plugin_activity = None;
        if let Some(claim) = self.plugin_claim.take() {
            self.clear_claimed_status(claim);
        }
        self.plugin_run = self.plugin_run.wrapping_add(1);
    }
}

/// Bound the number of captured output lines and total bytes from a
/// popup/background plugin, so a chatty command can't balloon memory or the
/// redraw. Mirrors the log view's tail-buffer discipline.
const PLUGIN_MAX_LINES: usize = 5_000;
const PLUGIN_MAX_BYTES: usize = 1 << 20; // 1 MiB

/// A short, single-line preview of an argv for the confirmation dialog.
fn truncate_cmd(argv: &[String]) -> String {
    let joined = argv.join(" ");
    if joined.chars().count() > 120 {
        let mut s: String = joined.chars().take(119).collect();
        s.push('…');
        s
    } else {
        joined
    }
}

type SpawnOutcome = Result<std::io::Result<std::process::Output>, tokio::time::error::Elapsed>;

/// Split captured bytes into bounded display lines.
fn bounded_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(PLUGIN_MAX_BYTES)]);
    let mut lines: Vec<String> = text
        .lines()
        .take(PLUGIN_MAX_LINES)
        .map(str::to_string)
        .collect();
    if text.lines().count() > PLUGIN_MAX_LINES {
        lines.push(format!("… output truncated at {PLUGIN_MAX_LINES} lines"));
    }
    lines
}

/// First non-empty line of stderr, for a compact failure summary.
fn stderr_summary(stderr: &[u8]) -> String {
    crate::plugins::activity::plain_text(stderr)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("failed")
        .chars()
        .take(160)
        .collect()
}

/// Reduce one job's outcome to `(ok, stdout lines, short failure reason)`.
fn reduce_outcome(timeout: u64, outcome: SpawnOutcome) -> (bool, Vec<String>, String) {
    match outcome {
        Err(_) => {
            let r = format!("timed out after {timeout}s");
            (false, vec![r.clone()], r)
        }
        Ok(Err(e)) => {
            let r = format!("failed to start: {e}");
            (false, vec![format!("failed to run: {e}")], r)
        }
        Ok(Ok(out)) => {
            let mut lines = bounded_lines(&out.stdout);
            if out.status.success() {
                if lines.is_empty() {
                    lines.push("(no output)".into());
                }
                (true, lines, String::new())
            } else {
                let err = stderr_summary(&out.stderr);
                let reason = if err.is_empty() {
                    format!("exited {}", exit_label(&out.status))
                } else {
                    lines.push(String::new());
                    lines.push(format!("[stderr] {err}"));
                    format!("exited {} — {err}", exit_label(&out.status))
                };
                (false, lines, reason)
            }
        }
    }
}

fn reduce_plugin_outcome(
    timeout: u64,
    outcome: SpawnOutcome,
    report: bool,
) -> (
    bool,
    Vec<String>,
    String,
    Option<crate::plugins::ReportAction>,
) {
    let outcome = if report {
        match outcome {
            Ok(Ok(out)) if out.status.success() => {
                return match crate::plugins::render_report_with_action(&out.stdout) {
                    Ok((lines, action)) => (true, lines, String::new(), action),
                    Err(e) => (false, vec![e.clone()], e, None),
                };
            }
            other => other,
        }
    } else {
        outcome
    };
    let (ok, lines, reason) = reduce_outcome(timeout, outcome);
    (ok, lines, reason, None)
}

fn exit_label(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(c) => format!("code {c}"),
        None => "by signal".into(),
    }
}

/// Flash text for a launched popup/background run, noting the count on a bulk
/// run.
fn plugin_flash(name: &str, n: usize, suffix: &str) -> String {
    if n > 1 {
        format!("plugin: {name} ×{n}{suffix}…")
    } else {
        format!("plugin: {name}{suffix}…")
    }
}
