//! Native cluster mutation helpers:
//! - Deployment rollout pause / resume (`spec.paused`)
//! - Node taint / untaint (`spec.taints` with `resourceVersion` conflict safety)
//! - Bulk resource label / annotate (`metadata.labels` / `metadata.annotations`)
//!
//! Every mutation flows through `deny_readonly()`, `guard()`, `begin_guarded()`,
//! `context_epoch` validation, managed-resource warnings, and `:journal`.

use std::collections::BTreeMap;

use super::*;

/// Valid Kubernetes taint effects.
const VALID_TAINT_EFFECTS: &[&str] = &["NoSchedule", "PreferNoSchedule", "NoExecute"];

/// Whether `segment` is a valid lowercase DNS-1123 label (`[a-z0-9]([-a-z0-9]*[a-z0-9])?`, <= 63).
fn valid_dns_label(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    alnum(bytes[0]) && alnum(bytes[bytes.len() - 1]) && bytes.iter().all(|&b| alnum(b) || b == b'-')
}

/// Whether `prefix` is a valid DNS-1123 subdomain (<= 253 chars, dot-separated DNS labels).
fn valid_dns_subdomain(prefix: &str) -> bool {
    !prefix.is_empty() && prefix.len() <= 253 && prefix.split('.').all(valid_dns_label)
}

/// Whether `name` is a valid Kubernetes qualified-name suffix (`<= 63`, starts/ends
/// ASCII alphanumeric, middle `[A-Za-z0-9-_.]`).
fn valid_name_part(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Kubernetes `IsQualifiedName`: optional DNS-1123 subdomain prefix + `/` + name.
/// Shared by label keys, annotation keys, and taint keys.
pub(super) fn valid_k8s_qualified_name(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    match key.split_once('/') {
        Some((prefix, name)) => {
            !name.contains('/') && valid_dns_subdomain(prefix) && valid_name_part(name)
        }
        None => valid_name_part(key),
    }
}

/// Kubernetes `IsValidLabelValue`: empty string, or `<= 63` chars starting/ending
/// with ASCII alphanumeric and containing only `[A-Za-z0-9-_.]`.
pub(super) fn valid_k8s_label_value(value: &str) -> bool {
    value.is_empty() || valid_name_part(value)
}

/// A single taint add/update or remove operation (`kubectl taint` syntax).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TaintOp {
    Add {
        key: String,
        value: Option<String>,
        effect: String,
    },
    Remove {
        key: String,
        effect: Option<String>,
    },
}

impl TaintOp {
    pub(super) fn display(&self) -> String {
        match self {
            Self::Add {
                key,
                value: Some(value),
                effect,
            } => format!("set {key}={value}:{effect}"),
            Self::Add {
                key,
                value: None,
                effect,
            } => format!("set {key}:{effect}"),
            Self::Remove {
                key,
                effect: Some(effect),
            } => format!("remove {key}:{effect}"),
            Self::Remove { key, effect: None } => format!("remove {key}"),
        }
    }
}

/// Parse one or more space-separated `kubectl taint` expressions:
/// - `key=value:Effect` or `key:Effect` to add/update
/// - `key-` or `key:Effect-` to remove
pub(super) fn parse_taint_ops(input: &str) -> Result<Vec<TaintOp>, String> {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    if tokens.is_empty() {
        return Err("no taint specified".into());
    }
    let mut ops = Vec::with_capacity(tokens.len());
    for token in tokens {
        if let Some(stem) = token.strip_suffix('-') {
            if stem.contains('=') {
                return Err(format!(
                    "invalid taint removal '{token}': use key- or key:Effect- (omit =value)"
                ));
            }
            if let Some((key, effect)) = stem.split_once(':') {
                if !valid_k8s_qualified_name(key) {
                    return Err(format!("invalid taint key '{key}'"));
                }
                if !VALID_TAINT_EFFECTS.contains(&effect) {
                    return Err(format!(
                        "invalid taint effect '{effect}' (expected NoSchedule, PreferNoSchedule, or NoExecute)"
                    ));
                }
                ops.push(TaintOp::Remove {
                    key: key.to_string(),
                    effect: Some(effect.to_string()),
                });
            } else {
                if !valid_k8s_qualified_name(stem) {
                    return Err(format!("invalid taint key '{stem}'"));
                }
                ops.push(TaintOp::Remove {
                    key: stem.to_string(),
                    effect: None,
                });
            }
        } else {
            let Some((lhs, effect)) = token.split_once(':') else {
                return Err(format!(
                    "invalid taint '{token}': use key[=value]:Effect or key[:Effect]-"
                ));
            };
            if !VALID_TAINT_EFFECTS.contains(&effect) {
                return Err(format!(
                    "invalid taint effect '{effect}' (expected NoSchedule, PreferNoSchedule, or NoExecute)"
                ));
            }
            let (key, value) = match lhs.split_once('=') {
                Some((key, val)) => {
                    if !valid_k8s_label_value(val) {
                        return Err(format!("invalid taint value '{val}'"));
                    }
                    let value = if val.is_empty() {
                        None
                    } else {
                        Some(val.to_string())
                    };
                    (key, value)
                }
                None => (lhs, None),
            };
            if !valid_k8s_qualified_name(key) {
                return Err(format!("invalid taint key '{key}'"));
            }
            ops.push(TaintOp::Add {
                key: key.to_string(),
                value,
                effect: effect.to_string(),
            });
        }
    }
    Ok(ops)
}

/// Apply `ops` in order to a node's existing `spec.taints` entries. Returns the
/// resulting array and whether any taint actually changed.
pub(super) fn apply_taint_ops(existing: &[Value], ops: &[TaintOp]) -> (Vec<Value>, bool) {
    let mut taints = existing.to_vec();
    let mut changed = false;
    for op in ops {
        match op {
            TaintOp::Add { key, value, effect } => {
                if let Some(pos) = taints.iter().position(|t| {
                    t.get("key").and_then(Value::as_str) == Some(key.as_str())
                        && t.get("effect").and_then(Value::as_str) == Some(effect.as_str())
                }) {
                    let current = taints[pos]
                        .get("value")
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty());
                    if current != value.as_deref() {
                        if let Some(obj) = taints[pos].as_object_mut() {
                            match value {
                                Some(v) => {
                                    obj.insert("value".into(), Value::String(v.clone()));
                                }
                                None => {
                                    obj.remove("value");
                                }
                            }
                        }
                        changed = true;
                    }
                } else {
                    let mut entry = serde_json::Map::new();
                    entry.insert("key".into(), Value::String(key.clone()));
                    if let Some(v) = value {
                        entry.insert("value".into(), Value::String(v.clone()));
                    }
                    entry.insert("effect".into(), Value::String(effect.clone()));
                    taints.push(Value::Object(entry));
                    changed = true;
                }
            }
            TaintOp::Remove { key, effect } => {
                let before = taints.len();
                taints.retain(|t| {
                    let key_matches = t.get("key").and_then(Value::as_str) == Some(key.as_str());
                    let effect_matches = match effect {
                        Some(eff) => t.get("effect").and_then(Value::as_str) == Some(eff.as_str()),
                        None => true,
                    };
                    !(key_matches && effect_matches)
                });
                if taints.len() != before {
                    changed = true;
                }
            }
        }
    }
    (taints, changed)
}

/// Build an RFC 6902 JSON Patch for updating `spec.taints` on `live`, guarded
/// by an atomic `test` operation on `/metadata/resourceVersion`. Fails closed
/// when the live node has no `resourceVersion` or a non-object `spec`.
pub(super) fn taint_json_patch(
    live: &DynamicObject,
    next_taints: Vec<Value>,
) -> Result<Value, String> {
    let rv = live
        .metadata
        .resource_version
        .as_deref()
        .filter(|rv| !rv.is_empty())
        .ok_or_else(|| "node is missing metadata.resourceVersion".to_string())?;
    let mut ops = vec![json!({
        "op": "test",
        "path": "/metadata/resourceVersion",
        "value": rv,
    })];
    match live.data.get("spec") {
        Some(Value::Object(spec)) => {
            let has_taints = spec.contains_key("taints");
            if has_taints {
                if next_taints.is_empty() {
                    ops.push(json!({
                        "op": "remove",
                        "path": "/spec/taints",
                    }));
                } else {
                    ops.push(json!({
                        "op": "replace",
                        "path": "/spec/taints",
                        "value": next_taints,
                    }));
                }
            } else if !next_taints.is_empty() {
                ops.push(json!({
                    "op": "add",
                    "path": "/spec/taints",
                    "value": next_taints,
                }));
            }
        }
        None | Some(Value::Null) => {
            if !next_taints.is_empty() {
                ops.push(json!({
                    "op": "add",
                    "path": "/spec",
                    "value": {},
                }));
                ops.push(json!({
                    "op": "add",
                    "path": "/spec/taints",
                    "value": next_taints,
                }));
            }
        }
        Some(_) => return Err("node spec is not an object".into()),
    }
    Ok(Value::Array(ops))
}

fn build_json_patch_request(
    resource_url: &str,
    name: &str,
    patch: &Value,
) -> Result<http::Request<Vec<u8>>, String> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '?', '#', '%']) {
        return Err(format!("invalid node name '{name}'"));
    }
    let body = serde_json::to_vec(patch).map_err(|e| format!("serialize patch: {e}"))?;
    let mut req = http::Request::patch(format!("{resource_url}/{name}"))
        .header(http::header::ACCEPT, "application/json")
        .header(http::header::CONTENT_TYPE, "application/json-patch+json")
        .body(body)
        .map_err(|e| format!("build patch request: {e}"))?;
    req.extensions_mut().insert("patch");
    Ok(req)
}

fn format_taint_api_error(name: &str, error: kube::Error) -> String {
    match error {
        kube::Error::Api(status) if status.code == 409 => {
            format!("taint {name} failed: conflict (409) — node changed since it was read; retry")
        }
        kube::Error::Api(status) if status.code == 422 => {
            let lower = status.message.to_ascii_lowercase();
            let is_test_conflict = status.message.is_empty()
                || lower.contains("test")
                || lower.contains("resourceversion")
                || lower.contains("does not match")
                || lower.contains("not equal")
                || lower.contains("conflict");
            if is_test_conflict {
                format!(
                    "taint {name} failed: conflict (422) — node changed since it was read; retry"
                )
            } else {
                format!(
                    "taint {name} failed (422 — node may have changed since it was read): {}",
                    status.message
                )
            }
        }
        e => format!("taint {name} failed: {e}"),
    }
}

/// Whether we are patching `metadata.labels` or `metadata.annotations`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MetadataField {
    Labels,
    Annotations,
}

impl MetadataField {
    pub(super) fn action(self) -> &'static str {
        match self {
            Self::Labels => "label",
            Self::Annotations => "annotate",
        }
    }

    pub(super) fn json_field(self) -> &'static str {
        match self {
            Self::Labels => "labels",
            Self::Annotations => "annotations",
        }
    }

    pub(super) fn verb_title(self) -> &'static str {
        match self {
            Self::Labels => "Label",
            Self::Annotations => "Annotate",
        }
    }

    pub(super) fn verb_ing(self) -> &'static str {
        match self {
            Self::Labels => "labeling",
            Self::Annotations => "annotating",
        }
    }

    pub(super) fn verb_done(self) -> &'static str {
        match self {
            Self::Labels => "labeled",
            Self::Annotations => "annotated",
        }
    }

    pub(super) fn noun_plural(self) -> &'static str {
        match self {
            Self::Labels => "labels",
            Self::Annotations => "annotations",
        }
    }
}

/// One label or annotation change (`Some(value)` sets, `None` removes via `null`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MetadataOp {
    pub key: String,
    pub value: Option<String>,
}

impl MetadataOp {
    fn display(&self) -> String {
        match &self.value {
            Some(v) => format!("set {}={v}", self.key),
            None => format!("remove {}", self.key),
        }
    }
}

/// Split space-separated tokens while supporting optional single- or double-quoted
/// substrings (e.g. `note="hello world"`).
fn split_quoted_tokens(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\')
                    {
                        chars.next();
                        current.push(next);
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    has_token = true;
                }
                c if c.is_whitespace() => {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                c => {
                    current.push(c);
                    has_token = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err("unterminated quote in input".into());
    }
    if has_token {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Parse space-separated `key=value` and `key-` pairs for labels or annotations.
pub(super) fn parse_metadata_ops(
    input: &str,
    field: MetadataField,
) -> Result<Vec<MetadataOp>, String> {
    let tokens = split_quoted_tokens(input)?;
    if tokens.is_empty() {
        return Err(format!("no {} specified", field.noun_plural()));
    }
    let mut map: BTreeMap<String, Option<String>> = BTreeMap::new();
    for token in tokens {
        if let Some((key, value)) = token.split_once('=') {
            if !valid_k8s_qualified_name(key) {
                return Err(format!("invalid {} key '{key}'", field.action()));
            }
            if field == MetadataField::Labels && !valid_k8s_label_value(value) {
                return Err(format!(
                    "invalid label value '{value}' for '{key}' (<= 63 chars, [A-Za-z0-9-_.] starting/ending alphanumeric)"
                ));
            }
            map.insert(key.to_string(), Some(value.to_string()));
        } else if let Some(key) = token.strip_suffix('-') {
            if !valid_k8s_qualified_name(key) {
                return Err(format!("invalid {} key '{key}'", field.action()));
            }
            map.insert(key.to_string(), None);
        } else {
            return Err(format!(
                "invalid entry '{token}': use key=value to set or key- to remove"
            ));
        }
    }
    Ok(map
        .into_iter()
        .map(|(key, value)| MetadataOp { key, value })
        .collect())
}

/// Build a JSON Merge Patch for `metadata.labels` or `metadata.annotations`.
/// Removed keys are encoded as JSON `null`.
pub(super) fn metadata_merge_patch(field: MetadataField, ops: &[MetadataOp]) -> Value {
    let mut entries = serde_json::Map::new();
    for op in ops {
        let val = match &op.value {
            Some(v) => Value::String(v.clone()),
            None => Value::Null,
        };
        entries.insert(op.key.clone(), val);
    }
    json!({
        "metadata": {
            field.json_field(): Value::Object(entries)
        }
    })
}

fn is_deployment_paused(obj: &DynamicObject) -> bool {
    obj.data
        .pointer("/spec/paused")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn managed_warning_for(objs: &[DynamicObject], consequence: &str) -> Option<String> {
    let managed: Vec<String> = objs.iter().filter_map(managed_by).collect();
    let (mine, total) = (managed.len(), objs.len());
    let first = managed.into_iter().next()?;
    Some(if total == 1 {
        format!("⚠ Managed by {first} — {consequence}.")
    } else {
        format!("⚠ {mine}/{total} managed (e.g. {first}) — {consequence}.")
    })
}

fn format_target_list(plural: &str, targets: &[(String, String)]) -> String {
    match targets {
        [(name, ns)] if ns.is_empty() => format!("{} {name}", trim_s(plural)),
        [(name, ns)] => format!("{} {name} in {ns}", trim_s(plural)),
        many => format!("{} {plural}", many.len()),
    }
}

fn target_name_hint(targets: &[(String, String)]) -> String {
    match targets {
        [(name, _)] => name.clone(),
        many => many.len().to_string(),
    }
}

impl App {
    // ----- Deployment rollout pause / resume -----------------------------

    /// Pause or resume Deployment rollout (`spec.paused`).
    /// `desired = None` toggles based on current state; `Some(true)` pauses;
    /// `Some(false)` resumes.
    pub(super) fn request_rollout_pause(&mut self, desired: Option<bool>) {
        if self.deny_readonly() || self.deny_revision_mutation() {
            return;
        }
        if self.kind_plural != "deployments" {
            self.flash_warn("rollout pause/resume applies to deployments");
            return;
        }
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let objs = self.action_target_objects();
        if objs.is_empty() {
            return;
        }
        let pause = match desired {
            Some(true) => {
                if objs.iter().all(is_deployment_paused) {
                    self.flash_warn("already paused");
                    return;
                }
                true
            }
            Some(false) => {
                if objs.iter().all(|o| !is_deployment_paused(o)) {
                    self.flash_warn("not paused");
                    return;
                }
                false
            }
            None => !objs.iter().all(is_deployment_paused),
        };
        let targets: Vec<(String, String)> = objs
            .iter()
            .map(|o| {
                (
                    o.metadata.name.clone().unwrap_or_default(),
                    o.metadata.namespace.clone().unwrap_or_default(),
                )
            })
            .collect();
        let action = if pause {
            "rollout-pause"
        } else {
            "rollout-resume"
        };
        let Some(level) = self.guard(action, "deployments", &targets, ConfirmLevel::Plain) else {
            return;
        };
        let verb = if pause { "Pause" } else { "Resume" };
        let managed = managed_warning_for(&objs, "it may revert this change");
        let question = format!(
            "{verb} rollout of {}?",
            format_target_list("deployments", &targets)
        );
        let label = match &managed {
            Some(warning) => format!("{warning}\n\n{question}"),
            None => question.clone(),
        };
        let name_hint = target_name_hint(&targets);
        self.begin_guarded(
            ConfirmAction::RolloutPause {
                kind,
                targets,
                paused: pause,
            },
            label,
            level,
            name_hint,
        );
        if self.mode == Mode::Prompt {
            let warning = managed.map(|w| format!("{w}\n\n")).unwrap_or_default();
            self.prompt_label = format!("{question}\n\n{warning}{}", self.prompt_label);
            self.popup_scroll = usize::MAX;
        }
    }

    pub(super) fn do_rollout_pause(
        &mut self,
        kind: Kind,
        targets: Vec<(String, String)>,
        paused: bool,
    ) {
        if self.deny_readonly() {
            return;
        }
        let action = if paused {
            "rollout-pause"
        } else {
            "rollout-resume"
        };
        let label = match targets.as_slice() {
            [(name, ns)] => format!("{name} in {ns}"),
            many => format!("{} {}", many.len(), kind.ar.plural),
        };
        self.note_action(action, label.clone());
        let (verb_ing, verb_done) = if paused {
            ("pausing rollout of", "paused rollout of")
        } else {
            ("resuming rollout of", "resumed rollout of")
        };
        let claim = self.claim_status(format!("{verb_ing} {label}…"));
        let ok_message = format!("{verb_done} {label}");
        let patch = json!({ "spec": { "paused": paused } });
        self.spawn_patch_action(
            kind,
            targets,
            Patch::Merge(patch),
            claim,
            ok_message,
            move |name, ns, e| format!("{action} {name} in {ns} failed: {e}"),
        );
    }

    // ----- Node taint / untaint ------------------------------------------

    /// Start taint/untaint on marked nodes or the selected node.
    /// `inline` carries arguments passed via `:taint <spec...>`.
    pub(super) fn request_taint(&mut self, inline: Option<&str>) {
        if self.deny_readonly() {
            return;
        }
        if self.kind_plural != "nodes" {
            self.flash_warn("taint applies to nodes");
            return;
        }
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let objs = self.action_target_objects();
        if objs.is_empty() {
            return;
        }
        let targets: Vec<String> = objs
            .iter()
            .filter_map(|o| o.metadata.name.clone())
            .collect();
        if targets.is_empty() {
            return;
        }
        let pairs: Vec<(String, String)> = targets
            .iter()
            .map(|name| (name.clone(), String::new()))
            .collect();
        if self
            .guard("taint", "nodes", &pairs, ConfirmLevel::Plain)
            .is_none()
        {
            return;
        }
        let managed = managed_warning_for(&objs, "it may revert this change");
        if let Some(spec) = inline {
            match parse_taint_ops(spec) {
                Ok(ops) => self.confirm_taint(kind, targets, managed, ops),
                Err(error) => self.flash_warn(&error),
            }
            return;
        }
        self.prompt_label = match targets.as_slice() {
            [name] => format!("Taint node {name} (key[=value]:Effect or key[:Effect]-):"),
            many => format!(
                "Taint {} nodes (key[=value]:Effect or key[:Effect]-):",
                many.len()
            ),
        };
        self.prompt_input.clear();
        self.arm_prompt(PromptKind::Taint {
            kind,
            targets,
            managed,
        });
        self.mode = Mode::Prompt;
    }

    pub(super) fn confirm_taint(
        &mut self,
        kind: Kind,
        targets: Vec<String>,
        managed: Option<String>,
        ops: Vec<TaintOp>,
    ) {
        if self.deny_readonly() {
            return;
        }
        let pairs: Vec<(String, String)> = targets
            .iter()
            .map(|name| (name.clone(), String::new()))
            .collect();
        let Some(level) = self.guard("taint", "nodes", &pairs, ConfirmLevel::Plain) else {
            return;
        };
        let summary = ops
            .iter()
            .map(TaintOp::display)
            .collect::<Vec<_>>()
            .join(" · ");
        let target_desc = match targets.as_slice() {
            [name] => format!("node {name}"),
            many => format!("{} nodes", many.len()),
        };
        let question = format!("Taint {target_desc}: {summary}?");
        let label = match &managed {
            Some(warning) => format!("{warning}\n\n{question}"),
            None => question.clone(),
        };
        let name_hint = match targets.as_slice() {
            [name] => name.clone(),
            many => many.len().to_string(),
        };
        self.begin_guarded(
            ConfirmAction::Taint { kind, targets, ops },
            label,
            level,
            name_hint,
        );
        if self.mode == Mode::Prompt {
            let warning = managed.map(|w| format!("{w}\n\n")).unwrap_or_default();
            self.prompt_label = format!("{question}\n\n{warning}{}", self.prompt_label);
            self.popup_scroll = usize::MAX;
        }
    }

    pub(super) fn do_taint(&mut self, kind: Kind, targets: Vec<String>, ops: Vec<TaintOp>) {
        if self.deny_readonly() {
            return;
        }
        let summary = ops
            .iter()
            .map(TaintOp::display)
            .collect::<Vec<_>>()
            .join(", ");
        self.note_action(format!("taint ({summary})"), node_targets_label(&targets));
        let progress = match targets.as_slice() {
            [name] => format!("tainting node {name}…"),
            many => format!("tainting {} nodes…", many.len()),
        };
        let claim = self.claim_status(progress);
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let api: Api<DynamicObject> = Api::all_with(client.clone(), &kind.ar);
            let resource_url = api.resource_url().to_string();
            let total = targets.len();
            let mut updated = 0usize;
            let mut unchanged = 0usize;
            let mut errors = Vec::new();
            for name in &targets {
                let live = match api.get(name).await {
                    Ok(live) => live,
                    Err(e) => {
                        errors.push(format!("read node {name} failed: {e}"));
                        continue;
                    }
                };
                let existing = live
                    .data
                    .pointer("/spec/taints")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let (next_taints, changed) = apply_taint_ops(existing, &ops);
                if !changed {
                    unchanged += 1;
                    continue;
                }
                let patch = match taint_json_patch(&live, next_taints) {
                    Ok(patch) => patch,
                    Err(e) => {
                        errors.push(format!("taint {name} failed: {e}"));
                        continue;
                    }
                };
                let req = match build_json_patch_request(&resource_url, name, &patch) {
                    Ok(req) => req,
                    Err(e) => {
                        errors.push(format!("taint {name} failed: {e}"));
                        continue;
                    }
                };
                match client.request::<Value>(req).await {
                    Ok(_) => updated += 1,
                    Err(e) => errors.push(format_taint_api_error(name, e)),
                }
            }
            let (message, err) = if !errors.is_empty() {
                (errors.join("; "), true)
            } else if updated == 0 && unchanged > 0 {
                let msg = if total == 1 {
                    format!("node {} unchanged (no matching taint change)", targets[0])
                } else {
                    format!("{total} nodes unchanged (no matching taint change)")
                };
                (msg, false)
            } else if total == 1 {
                (format!("tainted node {}", targets[0]), false)
            } else if unchanged > 0 {
                (
                    format!("tainted {updated}/{total} nodes ({unchanged} unchanged)"),
                    false,
                )
            } else {
                (format!("tainted {updated} nodes"), false)
            };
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

    // ----- Bulk label / annotate -----------------------------------------

    /// Start labeling or annotating marked rows or the selected row.
    /// `inline` carries arguments passed via `:label <pairs>` or `:annotate <pairs>`.
    pub(super) fn request_metadata_patch(&mut self, field: MetadataField, inline: Option<&str>) {
        if self.deny_readonly() || self.deny_revision_mutation() {
            return;
        }
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            self.flash_warn(&format!(
                "helm releases cannot be {} directly",
                field.verb_done()
            ));
            return;
        }
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let objs = self.action_target_objects();
        if objs.is_empty() {
            return;
        }
        let plural = kind.ar.plural.to_lowercase();
        let targets: Vec<(String, String)> = objs
            .iter()
            .map(|o| {
                (
                    o.metadata.name.clone().unwrap_or_default(),
                    o.metadata.namespace.clone().unwrap_or_default(),
                )
            })
            .collect();
        if self
            .guard(field.action(), &plural, &targets, ConfirmLevel::Plain)
            .is_none()
        {
            return;
        }
        let managed = managed_warning_for(&objs, "it may overwrite this change");
        if let Some(spec) = inline {
            match parse_metadata_ops(spec, field) {
                Ok(ops) => self.confirm_metadata_patch(kind, targets, field, managed, ops),
                Err(error) => self.flash_warn(&error),
            }
            return;
        }
        self.prompt_label = format!(
            "{} {} (key=value or key-):",
            field.verb_title(),
            format_target_list(&plural, &targets)
        );
        self.prompt_input.clear();
        self.arm_prompt(PromptKind::MetadataPatch {
            kind,
            targets,
            field,
            managed,
        });
        self.mode = Mode::Prompt;
    }

    pub(super) fn confirm_metadata_patch(
        &mut self,
        kind: Kind,
        targets: Vec<(String, String)>,
        field: MetadataField,
        managed: Option<String>,
        ops: Vec<MetadataOp>,
    ) {
        if self.deny_readonly() {
            return;
        }
        let plural = kind.ar.plural.to_lowercase();
        let Some(level) = self.guard(field.action(), &plural, &targets, ConfirmLevel::Plain) else {
            return;
        };
        let summary = ops
            .iter()
            .map(MetadataOp::display)
            .collect::<Vec<_>>()
            .join(" · ");
        let question = format!(
            "{} {}: {summary}?",
            field.verb_title(),
            format_target_list(&plural, &targets)
        );
        let label = match &managed {
            Some(warning) => format!("{warning}\n\n{question}"),
            None => question.clone(),
        };
        let name_hint = target_name_hint(&targets);
        self.begin_guarded(
            ConfirmAction::MetadataPatch {
                kind,
                targets,
                field,
                ops,
            },
            label,
            level,
            name_hint,
        );
        if self.mode == Mode::Prompt {
            let warning = managed.map(|w| format!("{w}\n\n")).unwrap_or_default();
            self.prompt_label = format!("{question}\n\n{warning}{}", self.prompt_label);
            self.popup_scroll = usize::MAX;
        }
    }

    pub(super) fn do_metadata_patch(
        &mut self,
        kind: Kind,
        targets: Vec<(String, String)>,
        field: MetadataField,
        ops: Vec<MetadataOp>,
    ) {
        if self.deny_readonly() {
            return;
        }
        let summary = ops
            .iter()
            .map(MetadataOp::display)
            .collect::<Vec<_>>()
            .join(", ");
        let target_label = match targets.as_slice() {
            [(name, ns)] if ns.is_empty() => name.clone(),
            [(name, ns)] => format!("{name} in {ns}"),
            many => format!("{} {}", many.len(), kind.ar.plural),
        };
        self.note_action(
            format!("{} ({summary})", field.action()),
            target_label.clone(),
        );
        let claim = self.claim_status(format!("{} {target_label}…", field.verb_ing()));
        let ok_message = format!("{} {target_label}", field.verb_done());
        let patch = metadata_merge_patch(field, &ops);
        let action_name = field.action();
        self.spawn_patch_action(
            kind,
            targets,
            Patch::Merge(patch),
            claim,
            ok_message,
            move |name, ns, e| {
                if ns.is_empty() {
                    format!("{action_name} {name} failed: {e}")
                } else {
                    format!("{action_name} {name} in {ns} failed: {e}")
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn k8s_qualified_name_and_label_value_validation() {
        for ok in [
            "env",
            "app.kubernetes.io/name",
            "a1",
            "foo_bar-baz.qux",
            "example.com/my-key_1.2",
        ] {
            assert!(valid_k8s_qualified_name(ok), "expected valid key: {ok}");
        }
        for bad in [
            "",
            "-bad",
            "bad-",
            ".bad",
            "bad.",
            "UPPER.com/key",
            "a/b/c",
            "/name",
            "prefix/",
            "bad space",
            &"a".repeat(64),
            &format!("{}/ok", "a".repeat(254)),
        ] {
            assert!(
                !valid_k8s_qualified_name(bad),
                "expected invalid key: {bad}"
            );
        }

        for ok in ["", "prod", "v1.2.3-rc_1", "A"] {
            assert!(
                valid_k8s_label_value(ok),
                "expected valid label value: {ok}"
            );
        }
        for bad in ["-bad", "bad-", "has space", "a/b", &"x".repeat(64)] {
            assert!(
                !valid_k8s_label_value(bad),
                "expected invalid label value: {bad}"
            );
        }
    }

    #[test]
    fn parse_taint_ops_handles_add_update_remove_and_rejects_bad_input() {
        let ops = parse_taint_ops(
            "dedicated=gpu:NoSchedule maintenance:PreferNoSchedule old- node.kubernetes.io/unschedulable:NoExecute-",
        )
        .unwrap();
        assert_eq!(
            ops,
            vec![
                TaintOp::Add {
                    key: "dedicated".into(),
                    value: Some("gpu".into()),
                    effect: "NoSchedule".into(),
                },
                TaintOp::Add {
                    key: "maintenance".into(),
                    value: None,
                    effect: "PreferNoSchedule".into(),
                },
                TaintOp::Remove {
                    key: "old".into(),
                    effect: None,
                },
                TaintOp::Remove {
                    key: "node.kubernetes.io/unschedulable".into(),
                    effect: Some("NoExecute".into()),
                },
            ]
        );

        for bad in [
            "",
            "   ",
            "missing-effect",
            "key=val:BogusEffect",
            ":NoSchedule",
            "bad key:NoSchedule",
            "key=bad/val:NoSchedule",
            "key=val:NoSchedule-",
            "key=val-",
            "key:InvalidEffect-",
            "-",
        ] {
            assert!(parse_taint_ops(bad).is_err(), "expected error for: {bad}");
        }
    }

    #[test]
    fn apply_taint_ops_updates_and_removes_cleanly() {
        let existing = vec![
            json!({"key": "dedicated", "value": "cpu", "effect": "NoSchedule"}),
            json!({"key": "dedicated", "value": "cpu", "effect": "NoExecute"}),
            json!({"key": "keep", "effect": "PreferNoSchedule"}),
        ];

        // Update existing value for matching key+effect.
        let (next, changed) = apply_taint_ops(
            &existing,
            &parse_taint_ops("dedicated=gpu:NoSchedule").unwrap(),
        );
        assert!(changed);
        assert_eq!(next.len(), 3);
        assert_eq!(next[0]["value"], "gpu");
        assert_eq!(next[1]["value"], "cpu");

        // Applying identical taint again is a no-op.
        let (_, changed_again) =
            apply_taint_ops(&next, &parse_taint_ops("dedicated=gpu:NoSchedule").unwrap());
        assert!(!changed_again);

        // Removing specific key:Effect leaves the other effect intact.
        let (next, changed) =
            apply_taint_ops(&next, &parse_taint_ops("dedicated:NoSchedule-").unwrap());
        assert!(changed);
        assert_eq!(next.len(), 2);
        assert_eq!(next[0]["effect"], "NoExecute");

        // Removing key- removes all effects for that key.
        let (next, changed) = apply_taint_ops(&existing, &parse_taint_ops("dedicated-").unwrap());
        assert!(changed);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0]["key"], "keep");

        // Removing nonexistent key is a no-op.
        let (_, changed) = apply_taint_ops(&existing, &parse_taint_ops("absent-").unwrap());
        assert!(!changed);
    }

    #[test]
    fn taint_json_patch_pins_resource_version_and_handles_add_replace_remove() {
        let node = |v: Value| serde_json::from_value::<DynamicObject>(v).unwrap();
        let taint = json!({"key": "gpu", "value": "true", "effect": "NoSchedule"});

        // Fails closed when metadata.resourceVersion is missing or empty.
        let no_rv = node(json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "n1"},
            "spec": {}
        }));
        assert!(taint_json_patch(&no_rv, vec![taint.clone()]).is_err());

        // Existing spec without taints -> test rv + add /spec/taints.
        let no_taints = node(json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "n1", "resourceVersion": "42"},
            "spec": {"podCIDR": "10.0.0.0/24"}
        }));
        assert_eq!(
            taint_json_patch(&no_taints, vec![taint.clone()]).unwrap(),
            json!([
                {"op": "test", "path": "/metadata/resourceVersion", "value": "42"},
                {"op": "add", "path": "/spec/taints", "value": [taint]},
            ])
        );

        // Existing spec.taints -> replace when non-empty, remove when emptied.
        let with_taints = node(json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "n1", "resourceVersion": "43"},
            "spec": {"taints": [{"key": "old", "effect": "NoSchedule"}]}
        }));
        assert_eq!(
            taint_json_patch(&with_taints, vec![taint.clone()]).unwrap(),
            json!([
                {"op": "test", "path": "/metadata/resourceVersion", "value": "43"},
                {"op": "replace", "path": "/spec/taints", "value": [taint]},
            ])
        );
        assert_eq!(
            taint_json_patch(&with_taints, vec![]).unwrap(),
            json!([
                {"op": "test", "path": "/metadata/resourceVersion", "value": "43"},
                {"op": "remove", "path": "/spec/taints"},
            ])
        );

        // Missing spec -> test rv + add /spec {} + add /spec/taints.
        let no_spec = node(json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "n1", "resourceVersion": "44"}
        }));
        assert_eq!(
            taint_json_patch(&no_spec, vec![taint.clone()]).unwrap(),
            json!([
                {"op": "test", "path": "/metadata/resourceVersion", "value": "44"},
                {"op": "add", "path": "/spec", "value": {}},
                {"op": "add", "path": "/spec/taints", "value": [taint]},
            ])
        );

        // Non-object spec fails closed.
        let bad_spec = node(json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "n1", "resourceVersion": "45"},
            "spec": "corrupt"
        }));
        assert!(taint_json_patch(&bad_spec, vec![]).is_err());
    }

    #[test]
    fn parse_metadata_ops_handles_labels_annotations_quotes_and_removals() {
        let labels =
            parse_metadata_ops("env=prod tier=web old- env=staging", MetadataField::Labels)
                .unwrap();
        assert_eq!(
            labels,
            vec![
                MetadataOp {
                    key: "env".into(),
                    value: Some("staging".into()),
                },
                MetadataOp {
                    key: "old".into(),
                    value: None,
                },
                MetadataOp {
                    key: "tier".into(),
                    value: Some("web".into()),
                },
            ]
        );
        assert_eq!(
            metadata_merge_patch(MetadataField::Labels, &labels),
            json!({
                "metadata": {
                    "labels": {
                        "env": "staging",
                        "old": null,
                        "tier": "web"
                    }
                }
            })
        );

        let ann = parse_metadata_ops(
            r#"example.com/note="hello world" owner= drop-"#,
            MetadataField::Annotations,
        )
        .unwrap();
        assert_eq!(
            ann,
            vec![
                MetadataOp {
                    key: "drop".into(),
                    value: None,
                },
                MetadataOp {
                    key: "example.com/note".into(),
                    value: Some("hello world".into()),
                },
                MetadataOp {
                    key: "owner".into(),
                    value: Some(String::new()),
                },
            ]
        );

        // Invalid label value rejected for labels, allowed for annotations.
        assert!(parse_metadata_ops("msg=\"hello world\"", MetadataField::Labels).is_err());
        assert!(parse_metadata_ops("msg=\"hello world\"", MetadataField::Annotations).is_ok());

        // Malformed inputs rejected.
        for bad in ["", "justkey", "=val", "-", "bad key=val", "note=\"unclosed"] {
            assert!(
                parse_metadata_ops(bad, MetadataField::Labels).is_err(),
                "expected error for: {bad}"
            );
        }
    }
}
