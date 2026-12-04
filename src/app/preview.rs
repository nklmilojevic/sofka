use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Duration;

use kube::api::ListParams;
use kube::core::{DynamicObject, TypeMeta};
use ratatui::layout::Rect;
use tokio::task::JoinHandle;

use super::{
    App, ConfigApplyMode, Mode, Scrollable, SuggestKind, Suggestion, explain, helpers, refresh,
    workloads,
};
use crate::config::{PreviewConfig, PreviewLayout, PreviewMode};
use crate::k8s::Kind;
use crate::store::{EventLine, Msg, PreviewContent};

/// Debounce delay before firing off-thread Describe / Events / Explain fetches
/// so fast `j`/`k` scrolling never spams the Kubernetes API or `kubectl`.
pub(crate) const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(150);

/// Lines moved per `preview_scroll_up` / `preview_scroll_down` keypress.
pub(crate) const PREVIEW_SCROLL_STEP: i32 = 3;

/// Valid subarguments accepted by `:preview` (also used for palette completion).
pub(crate) const PREVIEW_ARGS: &[&str] = &[
    "yaml", "describe", "events", "explain", "right", "bottom", "on", "off",
];

#[cfg(test)]
pub(crate) type PreviewFetcher = std::sync::Arc<
    dyn Fn(
            PreviewMode,
            PreviewTarget,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PreviewContent> + Send>>
        + Send
        + Sync,
>;

/// Snapshot of the table row the preview pane is displaying or fetching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreviewTarget {
    pub kind_plural: String,
    pub group: String,
    pub version: String,
    pub kind: String,
    pub namespace: String,
    pub name: String,
    pub uid: Option<String>,
    pub resource_version: Option<String>,
}

impl PreviewTarget {
    fn from_object(kind_plural: &str, kind: Option<&Kind>, obj: &DynamicObject) -> Self {
        let (group, version, kind_name) = match kind {
            Some(k) => (k.ar.group.clone(), k.ar.version.clone(), k.ar.kind.clone()),
            None => (String::new(), String::new(), String::new()),
        };
        Self {
            kind_plural: kind_plural.to_string(),
            group,
            version,
            kind: kind_name,
            namespace: obj.metadata.namespace.clone().unwrap_or_default(),
            name: obj.metadata.name.clone().unwrap_or_default(),
            uid: obj.metadata.uid.clone(),
            resource_version: obj.metadata.resource_version.clone(),
        }
    }

    fn same_object(&self, other: &Self) -> bool {
        self.kind_plural == other.kind_plural
            && self.group == other.group
            && self.version == other.version
            && self.kind == other.kind
            && self.namespace == other.namespace
            && self.name == other.name
            && self.uid == other.uid
    }
}

/// Per-line styling metadata paired with [`PreviewState::doc`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PreviewBody {
    Empty(String),
    Loading(String),
    Yaml,
    Describe,
    /// `true` for Normal events, `false` for Warning/other; index 0 is header.
    Events(Vec<bool>),
    /// Severity level for each finding line.
    Explain(Vec<crate::explain::Level>),
}

impl Default for PreviewBody {
    fn default() -> Self {
        Self::Empty("(no selection)".into())
    }
}

/// Runtime state for the optional live preview split pane in table mode.
pub struct PreviewState {
    pub enabled: bool,
    pub layout: PreviewLayout,
    pub mode: PreviewMode,
    pub min_width: u16,
    pub percent: u16,
    /// Rendered document content and viewport/scroll state (always wrapped).
    pub doc: Scrollable,
    pub(crate) body: PreviewBody,
    pub(crate) target: Option<PreviewTarget>,
    pub(crate) fetched_mode: Option<PreviewMode>,
    pub target_name: String,
    pub loading: bool,
    pub(crate) request: u64,
    pub(crate) task: Option<JoinHandle<()>>,
    pub(crate) debounce: Duration,
    /// Last terminal width observed by the renderer (`None` before first draw).
    pub(crate) last_frame_width: Option<u16>,
    /// Last rendered preview pane rect, for mouse wheel routing.
    pub(crate) hit: RefCell<Option<Rect>>,
    #[cfg(test)]
    pub(crate) fetcher: Option<PreviewFetcher>,
}

impl Default for PreviewState {
    fn default() -> Self {
        let defaults = PreviewConfig::default();
        Self {
            enabled: defaults.enabled,
            layout: defaults.layout,
            mode: defaults.mode,
            min_width: defaults.min_width,
            percent: defaults.effective_percent(),
            doc: Scrollable {
                wrap: true,
                ..Default::default()
            },
            body: PreviewBody::default(),
            target: None,
            fetched_mode: None,
            target_name: String::new(),
            loading: false,
            request: 0,
            task: None,
            debounce: PREVIEW_DEBOUNCE,
            last_frame_width: None,
            hit: RefCell::new(None),
            #[cfg(test)]
            fetcher: None,
        }
    }
}

impl Drop for PreviewState {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl PreviewState {
    /// Whether the last observed terminal width (if any) meets `min_width`.
    pub fn width_allows(&self) -> bool {
        self.last_frame_width
            .is_none_or(|width| width >= self.min_width)
    }

    /// Whether the split pane should be shown at `frame_width`.
    pub fn visible_at(&self, frame_width: u16) -> bool {
        self.enabled && frame_width >= self.min_width
    }

    fn set_doc_lines(&mut self, lines: Vec<String>, preserve_scroll: bool) {
        self.doc.wrap = true;
        if preserve_scroll {
            self.doc.replace_lines(VecDeque::from(lines));
        } else {
            self.doc.scroll = 0;
            self.doc.hscroll = 0;
            self.doc.replace_lines(VecDeque::from(lines));
            self.doc.scroll = 0;
        }
    }
}

impl App {
    /// Apply `[preview]` settings from [`App::apply_config`].
    pub(super) fn apply_preview_config(&mut self, cfg: PreviewConfig, mode: ConfigApplyMode) {
        match mode {
            ConfigApplyMode::Startup => {
                self.preview.enabled = cfg.enabled;
                self.preview.layout = cfg.layout;
                self.preview.mode = cfg.mode;
            }
            ConfigApplyMode::Reload | ConfigApplyMode::ContextSwitch => {
                if cfg.enabled != self.preview_cfg.enabled {
                    self.preview.enabled = cfg.enabled;
                }
                if cfg.layout != self.preview_cfg.layout {
                    self.preview.layout = cfg.layout;
                }
                if cfg.mode != self.preview_cfg.mode {
                    self.preview.mode = cfg.mode;
                }
            }
        }
        self.preview.min_width = cfg.min_width;
        self.preview.percent = cfg.effective_percent();
        self.preview_cfg = cfg;

        if !self.preview.enabled {
            self.cancel_preview_fetch();
        } else {
            self.sync_preview();
        }
    }

    /// Record the last rendered preview area so mouse wheel scrolling can tell
    /// the preview pane from the table pane.
    pub fn record_preview_hit(&self, area: Option<Rect>) {
        *self.preview.hit.borrow_mut() = area;
    }

    /// Whether terminal cell `(col, row)` falls inside the rendered preview pane.
    pub(super) fn preview_contains(&self, col: u16, row: u16) -> bool {
        self.preview.hit.borrow().is_some_and(|rect| {
            col >= rect.x
                && col < rect.x.saturating_add(rect.width)
                && row >= rect.y
                && row < rect.y.saturating_add(rect.height)
        })
    }

    /// Called by the renderer when drawing the table area so narrow terminals
    /// auto-hide the split pane without losing `preview.enabled`, and widening
    /// the terminal resumes live updates cleanly.
    pub fn sync_preview_visibility(&mut self, frame_width: u16) -> bool {
        let was_allowed = self.preview.width_allows();
        self.preview.last_frame_width = Some(frame_width);
        let visible = self.preview.visible_at(frame_width);
        if !visible {
            if self.preview.task.is_some() {
                self.cancel_preview_fetch();
                self.preview.fetched_mode = None;
            }
        } else if !was_allowed || self.preview.fetched_mode != Some(self.preview.mode) {
            self.sync_preview();
        }
        visible
    }

    /// Toggle the live preview split pane on or off (`alt-p` / `:preview`).
    pub(super) fn toggle_preview(&mut self) {
        self.preview.enabled = !self.preview.enabled;
        if self.preview.enabled {
            self.sync_preview();
            self.flash_preview_state();
        } else {
            self.cancel_preview_fetch();
            self.set_flash("preview: off");
        }
    }

    /// Cycle the live preview content mode (`alt-m`): YAML → Describe → Events → Explain.
    pub(super) fn cycle_preview_mode(&mut self) {
        self.preview.mode = self.preview.mode.next();
        if self.preview.enabled {
            self.sync_preview();
            self.flash_preview_state();
        } else {
            self.set_flash(format!(
                "preview mode: {} (off)",
                self.preview.mode.as_str()
            ));
        }
    }

    /// Scroll the live preview pane vertically while keeping the table cursor fixed.
    pub(super) fn scroll_preview(&mut self, delta: i32) {
        if !self.preview.enabled || !self.preview.width_allows() {
            return;
        }
        self.preview.doc.scroll_by(delta);
    }

    /// Parse and execute `:preview [on|off|toggle|yaml|describe|events|explain|right|bottom]`.
    pub(super) fn run_preview_command(&mut self, args: &str) {
        let tokens: Vec<String> = args
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        if tokens.is_empty() {
            self.toggle_preview();
            return;
        }

        let mut next_enabled = self.preview.enabled;
        let mut next_mode = self.preview.mode;
        let mut next_layout = self.preview.layout;
        let mut saw_enable_flag = false;

        for token in &tokens {
            match token.as_str() {
                "on" => {
                    next_enabled = true;
                    saw_enable_flag = true;
                }
                "off" => {
                    next_enabled = false;
                    saw_enable_flag = true;
                }
                "toggle" => {
                    next_enabled = !next_enabled;
                    saw_enable_flag = true;
                }
                "yaml" => next_mode = PreviewMode::Yaml,
                "describe" => next_mode = PreviewMode::Describe,
                "events" => next_mode = PreviewMode::Events,
                "explain" => next_mode = PreviewMode::Explain,
                "right" => next_layout = PreviewLayout::Right,
                "bottom" => next_layout = PreviewLayout::Bottom,
                _ => {
                    self.flash_warn(
                        "usage: :preview [on|off|toggle|yaml|describe|events|explain|right|bottom]",
                    );
                    return;
                }
            }
        }

        // Choosing a mode or layout implicitly turns the preview on unless `off` was given.
        if !saw_enable_flag {
            next_enabled = true;
        }

        self.preview.enabled = next_enabled;
        self.preview.mode = next_mode;
        self.preview.layout = next_layout;

        if self.preview.enabled {
            self.sync_preview();
            self.flash_preview_state();
        } else {
            self.cancel_preview_fetch();
            self.set_flash("preview: off");
        }
    }

    fn flash_preview_state(&mut self) {
        let mode = self.preview.mode.as_str();
        let layout = self.preview.layout.as_str();
        if self.preview.width_allows() {
            self.set_flash(format!("preview: on ({mode}, {layout})"));
        } else {
            self.set_flash(format!(
                "preview: on ({mode}, {layout}; hidden below {} cols)",
                self.preview.min_width
            ));
        }
    }

    /// Palette argument completions for `:preview <arg>`.
    pub(super) fn suggest_preview_args(&mut self) {
        let slot = preview_word(&self.command);
        let arg = self.command.split_whitespace().nth(slot).unwrap_or("");
        let mut scored: Vec<(i64, String)> = Vec::new();
        for &opt in PREVIEW_ARGS {
            if arg.is_empty() {
                scored.push((0, opt.to_string()));
            } else if let Some(score) = self.matcher.score(opt, arg) {
                let score = if opt.eq_ignore_ascii_case(arg) {
                    i64::MAX
                } else {
                    score
                };
                scored.push((score, opt.to_string()));
            }
        }
        if !arg.is_empty() {
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        }
        self.cmd_suggestions = scored
            .into_iter()
            .map(|(_, label)| Suggestion {
                label,
                kind: SuggestKind::PreviewArg,
            })
            .collect();
        self.cmd_sel = 0;
    }

    /// Abort any in-flight preview fetch and invalidate its request id.
    pub(super) fn cancel_preview_fetch(&mut self) {
        let was_pending = self.preview.task.is_some() || self.preview.loading;
        if let Some(task) = self.preview.task.take() {
            task.abort();
        }
        self.preview.request = self.preview.request.wrapping_add(1);
        self.preview.loading = false;
        if was_pending {
            self.preview.fetched_mode = None;
        }
    }

    /// Reset preview content and cancel any pending fetch (on context switch or watch change).
    pub(super) fn reset_preview(&mut self) {
        self.cancel_preview_fetch();
        self.preview.target = None;
        self.preview.fetched_mode = None;
        self.preview.target_name.clear();
        self.preview.body = PreviewBody::Empty("(no selection)".into());
        self.preview.set_doc_lines(Vec::new(), false);
    }

    /// Synchronize the preview pane with the currently selected table row.
    /// Safe to call after any input, watch batch, or config change: O(1) when
    /// disabled, hidden, or unchanged.
    pub(super) fn sync_preview(&mut self) {
        if !self.preview.enabled {
            return;
        }
        if self.overlay_host_mode() != Mode::Table {
            self.cancel_preview_fetch();
            return;
        }
        if !self.preview.width_allows() {
            self.cancel_preview_fetch();
            return;
        }

        if self.ns_resources_active() || self.api_resources_active() {
            self.cancel_preview_fetch();
            self.preview.target = None;
            self.preview.fetched_mode = Some(self.preview.mode);
            self.preview.target_name = self.kind_plural.clone();
            let msg = "Preview is not available in this catalog view.".to_string();
            self.preview.body = PreviewBody::Empty(msg.clone());
            self.preview.set_doc_lines(vec![msg], false);
            return;
        }

        let Some(obj) = self.selected() else {
            self.cancel_preview_fetch();
            self.preview.target = None;
            self.preview.fetched_mode = Some(self.preview.mode);
            self.preview.target_name.clear();
            let msg = "(no selection)".to_string();
            self.preview.body = PreviewBody::Empty(msg.clone());
            self.preview.set_doc_lines(vec![msg], false);
            return;
        };

        let row_kind = self.resolve_preview_kind(&obj);
        let row_plural = row_kind
            .as_ref()
            .map(|k| k.ar.plural.to_lowercase())
            .unwrap_or_else(|| self.kind_plural.clone());
        let target = PreviewTarget::from_object(&row_plural, row_kind.as_ref(), &obj);
        let mode = self.preview.mode;
        let is_helm = matches!(self.kind_plural.as_str(), "helm" | "helmhistory");

        if self.preview.target.as_ref() == Some(&target) && self.preview.fetched_mode == Some(mode)
        {
            return;
        }

        let same_object = self
            .preview
            .target
            .as_ref()
            .is_some_and(|prev| prev.same_object(&target))
            && self.preview.fetched_mode == Some(mode);

        // Async modes (Describe / Events / Explain) keep the already-fetched or
        // in-flight result when only `resourceVersion` bumps on the same object,
        // avoiding watch-driven refetch churn on busy clusters. YAML (and
        // synchronous Helm decodes) re-render immediately from memory.
        if same_object && !is_helm && mode != PreviewMode::Yaml {
            self.preview.target = Some(target);
            return;
        }

        self.cancel_preview_fetch();
        self.preview.target = Some(target.clone());
        self.preview.fetched_mode = Some(mode);
        self.preview.target_name = if target.name.is_empty() {
            "object".into()
        } else {
            target.name.clone()
        };

        // Helm storage Secrets are decoded synchronously in-memory.
        if is_helm {
            self.render_helm_preview(&obj, mode, same_object);
            return;
        }

        match mode {
            PreviewMode::Yaml => {
                let lines = self.preview_yaml_lines(row_kind.as_ref(), &obj);
                self.preview.body = PreviewBody::Yaml;
                self.preview.set_doc_lines(lines, same_object);
            }
            PreviewMode::Describe | PreviewMode::Events | PreviewMode::Explain => {
                self.schedule_async_preview(target, row_kind, obj, mode);
            }
        }
    }

    fn resolve_preview_kind(&self, obj: &DynamicObject) -> Option<Kind> {
        if self.workloads.is_some() {
            let (group, plural) = workloads::group_plural(obj)?;
            return self.cluster.resolve_in_group(plural, group);
        }
        self.kind.clone()
    }

    fn preview_yaml_lines(&self, kind: Option<&Kind>, obj: &DynamicObject) -> Vec<String> {
        let mut clean = obj.clone();
        clean.metadata.managed_fields = None;
        if let Some(kind) = kind
            && clean.types.is_none()
        {
            clean.types = Some(TypeMeta {
                api_version: kind.ar.api_version.clone(),
                kind: kind.ar.kind.clone(),
            });
        }
        serde_yaml::to_string(&clean)
            .unwrap_or_else(|e| format!("# error: {e}"))
            .lines()
            .map(String::from)
            .collect()
    }

    fn render_helm_preview(
        &mut self,
        obj: &DynamicObject,
        mode: PreviewMode,
        preserve_scroll: bool,
    ) {
        match mode {
            PreviewMode::Yaml => match crate::helm::decode(obj) {
                Some(rel) => {
                    let lines: Vec<String> = if rel.manifest.is_empty() {
                        vec!["<empty manifest>".into()]
                    } else {
                        rel.manifest.lines().map(String::from).collect()
                    };
                    self.preview.body = PreviewBody::Yaml;
                    self.preview.set_doc_lines(lines, preserve_scroll);
                }
                None => {
                    let msg = "could not decode this Helm release revision".to_string();
                    self.preview.body = PreviewBody::Empty(msg.clone());
                    self.preview.set_doc_lines(vec![msg], false);
                }
            },
            PreviewMode::Describe => match crate::helm::decode(obj) {
                Some(rel) => {
                    let lines: Vec<String> = if rel.notes.is_empty() {
                        vec!["<no notes>".into()]
                    } else {
                        rel.notes.lines().map(String::from).collect()
                    };
                    self.preview.body = PreviewBody::Describe;
                    self.preview.set_doc_lines(lines, preserve_scroll);
                }
                None => {
                    let msg = "could not decode this Helm release revision".to_string();
                    self.preview.body = PreviewBody::Empty(msg.clone());
                    self.preview.set_doc_lines(vec![msg], false);
                }
            },
            PreviewMode::Events => {
                let msg = "Events preview is not available for Helm releases.".to_string();
                self.preview.body = PreviewBody::Empty(msg.clone());
                self.preview.set_doc_lines(vec![msg], false);
            }
            PreviewMode::Explain => {
                let msg = "Explain preview is not available for Helm releases.".to_string();
                self.preview.body = PreviewBody::Empty(msg.clone());
                self.preview.set_doc_lines(vec![msg], false);
            }
        }
    }

    fn schedule_async_preview(
        &mut self,
        target: PreviewTarget,
        row_kind: Option<Kind>,
        obj: DynamicObject,
        mode: PreviewMode,
    ) {
        self.cancel_preview_fetch();
        self.preview.fetched_mode = Some(mode);
        let request = self.preview.request;
        let epoch = self.context_epoch;
        let generation = self.generation;
        let debounce = self.preview.debounce;
        let tx = self.tx.clone();

        self.preview.loading = true;
        let placeholder = match mode {
            PreviewMode::Describe => "loading describe…",
            PreviewMode::Events => "loading events…",
            PreviewMode::Explain => "gathering explain evidence…",
            PreviewMode::Yaml => "",
        }
        .to_string();
        self.preview.body = PreviewBody::Loading(placeholder.clone());
        self.preview.set_doc_lines(vec![placeholder], false);

        #[cfg(test)]
        if let Some(fetcher) = self.preview.fetcher.clone() {
            self.preview.task = Some(tokio::spawn(async move {
                if !debounce.is_zero() {
                    tokio::time::sleep(debounce).await;
                }
                let content = fetcher(mode, target).await;
                let _ = tx
                    .send(Msg::PreviewReady {
                        epoch,
                        generation,
                        request,
                        mode,
                        content,
                    })
                    .await;
            }));
            return;
        }

        match mode {
            PreviewMode::Describe => {
                let native = self.native_describe;
                let client = self.cluster.client.clone();
                let mut argv = self.kubectl_base();
                argv.push("describe".into());
                if !target.namespace.is_empty() {
                    argv.push("-n".into());
                    argv.push(target.namespace.clone());
                }
                let resource = match &row_kind {
                    Some(k) if !k.ar.group.is_empty() => {
                        format!("{}.{}.{}", k.ar.plural, k.ar.version, k.ar.group)
                    }
                    Some(k) => k.ar.plural.to_lowercase(),
                    None => target.kind_plural.clone(),
                };
                argv.extend(["--".into(), resource, target.name.clone()]);
                let fallback_yaml =
                    (!native).then(|| self.preview_yaml_lines(row_kind.as_ref(), &obj));

                self.preview.task = Some(tokio::spawn(async move {
                    if !debounce.is_zero() {
                        tokio::time::sleep(debounce).await;
                    }
                    let lines = if native
                        && let Some(kind) = &row_kind
                        && deskribe::supports(&kind.ar)
                    {
                        match deskribe::fetch(client, &kind.ar, &obj).await {
                            Ok((_, output)) => output.lines().map(String::from).collect(),
                            Err(err) => vec![format!("Describe failed: {err}")],
                        }
                    } else {
                        fetch_kubectl_describe(&argv, fallback_yaml).await
                    };
                    let _ = tx
                        .send(Msg::PreviewReady {
                            epoch,
                            generation,
                            request,
                            mode,
                            content: PreviewContent::Document(lines),
                        })
                        .await;
                }));
            }
            PreviewMode::Events => {
                let Some(events_kind) = self.cluster.resolve("events") else {
                    self.preview.loading = false;
                    let msg = "Events kind unavailable.".to_string();
                    self.preview.body = PreviewBody::Empty(msg.clone());
                    self.preview.set_doc_lines(vec![msg], false);
                    return;
                };
                let client = self.cluster.client.clone();
                let ar = events_kind.ar.clone();
                let namespaced = events_kind.namespaced;
                let is_events_v1 = ar.group == "events.k8s.io";
                let field = if is_events_v1 {
                    "regarding"
                } else {
                    "involvedObject"
                };
                let selector = target
                    .uid
                    .as_ref()
                    .filter(|u| !u.is_empty())
                    .map(|u| format!("{field}.uid={u}"))
                    .unwrap_or_else(|| {
                        let mut parts = vec![format!("{field}.name={}", target.name)];
                        if !target.namespace.is_empty() {
                            parts.push(format!("{field}.namespace={}", target.namespace));
                        }
                        parts.join(",")
                    });
                let watch_ns = target.namespace.clone();

                self.preview.task = Some(tokio::spawn(async move {
                    if !debounce.is_zero() {
                        tokio::time::sleep(debounce).await;
                    }
                    let api = crate::k8s::dynamic_api(client, &ar, namespaced, &watch_ns);
                    let params = ListParams::default().fields(&selector);
                    let lines = match api.list(&params).await {
                        Ok(list) => helpers::event_document(list.items.iter(), is_events_v1),
                        Err(err) => vec![EventLine::status(format!("error: {err}"))],
                    };
                    let _ = tx
                        .send(Msg::PreviewReady {
                            epoch,
                            generation,
                            request,
                            mode,
                            content: PreviewContent::Events(lines),
                        })
                        .await;
                }));
            }
            PreviewMode::Explain => {
                let Some(kind) = row_kind else {
                    self.preview.loading = false;
                    let msg = "Explain preview is unavailable for this resource.".to_string();
                    self.preview.body = PreviewBody::Empty(msg.clone());
                    self.preview.set_doc_lines(vec![msg], false);
                    return;
                };
                let mut stamped = obj;
                if stamped.types.is_none() {
                    stamped.types = Some(TypeMeta {
                        api_version: kind.ar.api_version.clone(),
                        kind: kind.ar.kind.clone(),
                    });
                }
                let kinds = self.explain_kinds(&stamped);
                let source = refresh::RefreshSource {
                    client: self.cluster.client.clone(),
                    kind,
                    object: stamped,
                    view: refresh::RefreshView::Explain {
                        kinds: Box::new(kinds.clone()),
                    },
                };

                self.preview.task = Some(tokio::spawn(async move {
                    if !debounce.is_zero() {
                        tokio::time::sleep(debounce).await;
                    }
                    let findings = match explain::gather_explain(&source, &kinds).await {
                        Ok(mut explained) => {
                            helpers::prepend_warn_finding(
                                &mut explained.findings,
                                explained.warning,
                            );
                            explained.findings
                        }
                        Err(error) => vec![crate::explain::Finding {
                            indent: 0,
                            level: crate::explain::Level::Critical,
                            text: format!("explain failed: {error}"),
                            target: None,
                        }],
                    };
                    let _ = tx
                        .send(Msg::PreviewReady {
                            epoch,
                            generation,
                            request,
                            mode,
                            content: PreviewContent::Explain(findings),
                        })
                        .await;
                }));
            }
            PreviewMode::Yaml => {}
        }
    }

    /// Apply an asynchronous preview result if it still matches the active
    /// context epoch, watch generation, request id, and preview mode.
    pub(super) fn receive_preview(
        &mut self,
        epoch: u64,
        generation: u64,
        request: u64,
        mode: PreviewMode,
        content: PreviewContent,
    ) {
        if epoch != self.context_epoch
            || generation != self.generation
            || request != self.preview.request
            || !self.preview.enabled
            || self.preview.mode != mode
        {
            return;
        }
        self.preview.loading = false;
        self.preview.task = None;

        let preserve_scroll = !matches!(
            self.preview.body,
            PreviewBody::Empty(_) | PreviewBody::Loading(_)
        );

        match content {
            PreviewContent::Document(lines) => {
                self.preview.body = if mode == PreviewMode::Yaml {
                    PreviewBody::Yaml
                } else {
                    PreviewBody::Describe
                };
                self.preview.set_doc_lines(lines, preserve_scroll);
            }
            PreviewContent::Events(lines) => {
                let normals: Vec<bool> = lines.iter().map(|l| l.normal).collect();
                let texts: Vec<String> = lines.into_iter().map(|l| l.text).collect();
                self.preview.body = PreviewBody::Events(normals);
                self.preview.set_doc_lines(texts, preserve_scroll);
            }
            PreviewContent::Explain(findings) => {
                if findings.is_empty() {
                    let msg = "No findings.".to_string();
                    self.preview.body = PreviewBody::Empty(msg.clone());
                    self.preview.set_doc_lines(vec![msg], false);
                } else {
                    let levels: Vec<crate::explain::Level> =
                        findings.iter().map(|f| f.level).collect();
                    let texts: Vec<String> = findings
                        .into_iter()
                        .map(|f| {
                            let indent = "  ".repeat(f.indent as usize);
                            if f.target.is_some() {
                                format!("{indent}{}  →", f.text)
                            } else {
                                format!("{indent}{}", f.text)
                            }
                        })
                        .collect();
                    self.preview.body = PreviewBody::Explain(levels);
                    self.preview.set_doc_lines(texts, preserve_scroll);
                }
            }
        }
    }
}

/// Which whitespace-separated word of a `:preview ...` command is being completed.
pub(super) fn preview_word(command: &str) -> usize {
    let words = command.split_whitespace().count();
    if command.ends_with(char::is_whitespace) {
        words.max(1)
    } else {
        words.saturating_sub(1).max(1)
    }
}

async fn fetch_kubectl_describe(
    argv: &[String],
    fallback_yaml: Option<Vec<String>>,
) -> Vec<String> {
    let output = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .kill_on_drop(true)
        .output()
        .await;
    let error = match output {
        Ok(out) if out.status.success() => {
            return String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(String::from)
                .collect();
        }
        Ok(out) => format!(
            "kubectl describe failed ({})",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("error")
        ),
        Err(err) => format!("kubectl describe could not start: {err}"),
    };
    match fallback_yaml {
        Some(mut yaml) => {
            yaml.insert(0, format!("# {error}; showing YAML"));
            yaml
        }
        None => vec![format!("Describe failed: {error}")],
    }
}
