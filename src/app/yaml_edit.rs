//! Native YAML resource editor (`e` in table, YAML, and describe views).
//!
//! Fetches the live object via the Kubernetes API, strips `managedFields` while
//! keeping `resourceVersion` for optimistic concurrency, writes it to a private
//! `0o600` temp file in a locked `0o700` directory, suspends for `$KUBE_EDITOR`
//! or `$EDITOR`, validates and diffs the edited YAML, confirms the changes
//! (with GitOps/controller warnings and guardrails), and applies them via
//! Kubernetes API `replace` pinned to `resourceVersion`.

use std::path::PathBuf;

use super::secret_edit::{
    EDIT_DIR_PREFIX, configured_editor, create_private, editor_argv, private_file_named,
    read_regular_nofollow,
};
use super::*;

/// Maximum recursion depth when collecting changed JSON paths.
const MAX_DIFF_DEPTH: usize = 32;

/// Maximum number of changed paths recorded for the confirmation summary.
const MAX_DIFF_PATHS: usize = 64;

/// Maximum number of changed paths printed inline in the confirmation summary.
const SHOWN_DIFF_PATHS: usize = 12;

/// Maximum number of unified `-`/`+` diff lines shown in the confirmation popup.
const MAX_DIFF_PREVIEW_LINES: usize = 16;

/// A Kubernetes resource open in `$EDITOR` as YAML.
pub(super) struct YamlEdit {
    dir: PathBuf,
    lock: Option<std::fs::File>,
    path: PathBuf,
    kind: Kind,
    object: DynamicObject,
    original_json: Value,
    written: String,
    from_document: bool,
}

impl Drop for YamlEdit {
    fn drop(&mut self) {
        // Windows cannot remove a directory holding an open file.
        if let Some(lock) = self.lock.take() {
            let _ = lock.unlock();
            drop(lock);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Strip noisy `managedFields` and stamp `apiVersion`/`kind` when absent, while
/// keeping `resourceVersion` intact for optimistic concurrency.
fn clean_for_edit(kind: &Kind, obj: &DynamicObject) -> DynamicObject {
    let mut clean = obj.clone();
    if clean.types.is_none() {
        clean.types = Some(TypeMeta {
            api_version: kind.ar.api_version.clone(),
            kind: kind.ar.kind.clone(),
        });
    }
    clean.metadata.managed_fields = None;
    clean
}

/// Render the YAML document written to the temp file, together with the
/// canonical JSON of the cleaned original object for semantic diffing.
pub(super) fn yaml_edit_document(
    kind: &Kind,
    obj: &DynamicObject,
) -> Result<(String, Value), String> {
    let clean = clean_for_edit(kind, obj);
    let original_json = serde_json::to_value(&clean).map_err(|e| e.to_string())?;
    let name = clean.metadata.name.as_deref().unwrap_or("");
    let ns = clean.metadata.namespace.as_deref().unwrap_or("");
    let title = if ns.is_empty() {
        format!("{} {name}", kind.ar.kind)
    } else {
        format!("{} {ns}/{name}", kind.ar.kind)
    };
    let mut doc = format!(
        "# Edit {title}\n\
         # Lines starting with '#' are ignored. managedFields are omitted.\n\
         # Save the file unchanged to cancel.\n"
    );
    let body = serde_yaml::to_string(&clean).map_err(|e| e.to_string())?;
    doc.push_str(&body);
    Ok((doc, original_json))
}

/// Parse and validate an edited YAML document against `kind` and `original`.
/// Preserves optimistic concurrency by refusing modified `resourceVersion`
/// values and restoring the original `resourceVersion` if the field was omitted.
pub(super) fn parse_yaml_edit(
    text: &str,
    kind: &Kind,
    original: &DynamicObject,
) -> Result<(DynamicObject, Value), String> {
    let yaml: serde_yaml::Value = serde_yaml::from_str(text).map_err(|e| e.to_string())?;
    match &yaml {
        serde_yaml::Value::Null => return Err("the document is empty".into()),
        serde_yaml::Value::Mapping(_) => {}
        _ => return Err("expected a YAML mapping for the Kubernetes object".into()),
    }
    let mut value = serde_json::to_value(&yaml).map_err(|e| e.to_string())?;
    let Some(root) = value.as_object_mut() else {
        return Err("expected a YAML mapping for the Kubernetes object".into());
    };

    if let Some(edited_kind) = root.get("kind") {
        if edited_kind.as_str() != Some(kind.ar.kind.as_str()) {
            return Err(format!(
                "kind cannot be changed (expected {})",
                kind.ar.kind
            ));
        }
    } else {
        root.insert("kind".into(), Value::String(kind.ar.kind.clone()));
    }

    if let Some(edited_api) = root.get("apiVersion") {
        if edited_api.as_str() != Some(kind.ar.api_version.as_str()) {
            return Err(format!(
                "apiVersion cannot be changed (expected {})",
                kind.ar.api_version
            ));
        }
    } else {
        root.insert(
            "apiVersion".into(),
            Value::String(kind.ar.api_version.clone()),
        );
    }

    let orig_name = original.metadata.name.as_deref().unwrap_or("");
    let orig_ns = original.metadata.namespace.as_deref().unwrap_or("");
    let orig_rv = original
        .metadata
        .resource_version
        .as_deref()
        .filter(|rv| !rv.is_empty());

    let Some(meta) = root.get_mut("metadata").and_then(Value::as_object_mut) else {
        return Err("metadata must be a mapping".into());
    };

    if meta.get("name").and_then(Value::as_str) != Some(orig_name) {
        return Err(format!(
            "metadata.name cannot be changed from '{orig_name}'"
        ));
    }

    if kind.namespaced {
        match meta.get("namespace") {
            Some(Value::String(ns)) if ns == orig_ns => {}
            Some(Value::Null) | None => {
                meta.insert("namespace".into(), Value::String(orig_ns.to_string()));
            }
            Some(_) => {
                return Err(format!(
                    "metadata.namespace cannot be changed from '{orig_ns}'"
                ));
            }
        }
    } else if meta
        .get("namespace")
        .and_then(Value::as_str)
        .is_some_and(|ns| !ns.is_empty())
    {
        return Err("cluster-scoped resource cannot have a namespace".into());
    }

    if let Some(rv) = orig_rv {
        match meta.get("resourceVersion") {
            Some(Value::String(edited_rv)) if edited_rv == rv => {}
            Some(Value::Null) | None => {
                meta.insert("resourceVersion".into(), Value::String(rv.to_string()));
            }
            Some(_) => {
                return Err("metadata.resourceVersion cannot be modified".into());
            }
        }
    }

    let mut obj: DynamicObject =
        serde_json::from_value(value).map_err(|e| format!("invalid Kubernetes object: {e}"))?;
    obj.metadata.managed_fields = None;
    let canonical = serde_json::to_value(&obj).map_err(|e| e.to_string())?;
    Ok((obj, canonical))
}

fn collect_diff_paths(
    original: &Value,
    edited: &Value,
    prefix: &str,
    depth: usize,
    out: &mut Vec<String>,
) {
    if out.len() >= MAX_DIFF_PATHS || original == edited {
        return;
    }
    if depth >= MAX_DIFF_DEPTH {
        out.push(if prefix.is_empty() {
            "<root>".into()
        } else {
            prefix.to_string()
        });
        return;
    }
    match (original, edited) {
        (Value::Object(a), Value::Object(b)) => {
            let mut keys: Vec<&str> = a.keys().chain(b.keys()).map(String::as_str).collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                if out.len() >= MAX_DIFF_PATHS {
                    break;
                }
                let child = if prefix.is_empty() {
                    key.to_string()
                } else {
                    format!("{prefix}.{key}")
                };
                match (a.get(key), b.get(key)) {
                    (Some(va), Some(vb)) => collect_diff_paths(va, vb, &child, depth + 1, out),
                    _ => out.push(child),
                }
            }
        }
        _ => out.push(if prefix.is_empty() {
            "<root>".into()
        } else {
            prefix.to_string()
        }),
    }
}

/// Build a concise, bounded summary of what changed between `original` and
/// `edited`. For Secrets, values are never included — only changed field paths.
pub(super) fn yaml_diff_summary(original: &Value, edited: &Value, is_secret: bool) -> String {
    let mut paths = Vec::new();
    collect_diff_paths(original, edited, "", 0, &mut paths);
    let fields = if paths.is_empty() {
        "fields updated".to_string()
    } else if paths.len() <= SHOWN_DIFF_PATHS {
        paths.join(", ")
    } else {
        let head = paths[..SHOWN_DIFF_PATHS].join(", ");
        let extra = paths.len() - SHOWN_DIFF_PATHS;
        format!("{head} (+{extra} more)")
    };

    if is_secret {
        return format!("Changed: {fields}");
    }

    let orig_yaml = serde_yaml::to_string(original).unwrap_or_default();
    let edit_yaml = serde_yaml::to_string(edited).unwrap_or_default();
    let diff: Vec<String> = details::diff_lines(&orig_yaml, &edit_yaml)
        .into_iter()
        .filter(|line| line.starts_with('-') || line.starts_with('+'))
        .collect();
    if diff.is_empty() {
        return format!("Changed: {fields}");
    }

    let mut preview = String::new();
    preview.push_str(&format!("Changed: {fields}\n"));
    for line in diff.iter().take(MAX_DIFF_PREVIEW_LINES) {
        preview.push('\n');
        preview.push_str(line);
    }
    if diff.len() > MAX_DIFF_PREVIEW_LINES {
        let extra = diff.len() - MAX_DIFF_PREVIEW_LINES;
        preview.push_str(&format!("\n… (+{extra} more diff lines)"));
    }
    preview
}

impl App {
    /// `e` in a resource table: check read-only and guardrails, then fetch the
    /// live object from the Kubernetes API before opening `$EDITOR`.
    pub(super) fn request_edit(&mut self) {
        if self.deny_readonly() || self.deny_revision_mutation() {
            return;
        }
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            self.flash_warn("helm releases cannot be edited directly");
            return;
        }
        if self.document_edit_task.is_some() {
            return;
        }
        let Some(kind) = self.kind.clone() else {
            return;
        };
        let Some(obj) = self.selected_ref().cloned() else {
            return;
        };
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let plural = kind.ar.plural.to_lowercase();
        let targets = [(name.clone(), ns)];
        let Some(level) = self.guard("edit", &plural, &targets, ConfirmLevel::None) else {
            return;
        };
        if plural == "secrets"
            && self
                .guard("secret-edit", &plural, &targets, level)
                .is_none()
        {
            return;
        }
        self.document_edit_request = self.document_edit_request.wrapping_add(1);
        let request = self.document_edit_request;
        let generation = self.generation;
        let epoch = self.context_epoch;
        let claim = self.claim_status(format!("reading {name}…"));
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        self.document_edit_task = Some(tokio::spawn(async move {
            let result = report_source(&client, &kind.ar, kind.namespaced, &obj)
                .await
                .map(Box::new);
            let _ = tx
                .send(Msg::ResourceEditRead {
                    generation,
                    epoch,
                    request,
                    claim,
                    kind,
                    result,
                })
                .await;
        }));
    }

    /// The live read for [`Self::request_edit`] came back.
    pub(super) fn edit_table_object(
        &mut self,
        claim: StatusClaim,
        kind: Kind,
        result: Result<Box<DynamicObject>, String>,
    ) {
        self.clear_claimed_status(claim);
        if self.mode != Mode::Table || self.deny_readonly() {
            return;
        }
        let fresh = match result {
            Ok(fresh) => *fresh,
            Err(error) => {
                self.flash_warn(&format!("cannot edit: {error}"));
                return;
            }
        };
        self.open_yaml_edit(kind, fresh, false);
    }

    /// Open `fresh` in `$KUBE_EDITOR` / `$EDITOR` as a private `0o600` YAML file.
    pub(super) fn open_yaml_edit(&mut self, kind: Kind, fresh: DynamicObject, from_document: bool) {
        if self.deny_readonly() {
            return;
        }
        let name = fresh.metadata.name.clone().unwrap_or_default();
        let ns = fresh.metadata.namespace.clone().unwrap_or_default();
        let plural = kind.ar.plural.to_lowercase();
        let targets = [(name, ns)];
        let Some(level) = self.guard("edit", &plural, &targets, ConfirmLevel::Plain) else {
            return;
        };
        if plural == "secrets"
            && self
                .guard("secret-edit", &plural, &targets, level)
                .is_none()
        {
            return;
        }
        let (written, original_json) = match yaml_edit_document(&kind, &fresh) {
            Ok(pair) => pair,
            Err(e) => {
                self.flash_warn(&format!("cannot edit: {e}"));
                return;
            }
        };
        let (dir, lock, path) = match private_file_named(EDIT_DIR_PREFIX, "resource.yaml", &written)
        {
            Ok(paths) => paths,
            Err(e) => {
                self.flash_warn(&format!("cannot edit: temp file: {e}"));
                return;
            }
        };
        self.pending = Some(Suspend::Shell(editor_argv(configured_editor(), &path)));
        self.yaml_edit = Some(YamlEdit {
            dir,
            lock: Some(lock),
            path,
            kind,
            object: fresh,
            original_json,
            written,
            from_document,
        });
    }

    /// The editor closed: read the edited YAML, delete the temp file, validate
    /// and diff against the original, and open the confirmation dialog.
    pub(super) fn finish_yaml_edit(&mut self) {
        let Some(edit) = self.yaml_edit.take() else {
            return;
        };
        if self.command_failure.is_some() {
            self.flash_warn("editor failed — resource not changed");
            return;
        }
        let bytes = read_regular_nofollow(&edit.path);
        let _ = std::fs::remove_file(&edit.path);
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(e) => {
                self.flash_warn(&format!("resource not changed: {e}"));
                return;
            }
        };
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(e) => {
                let text = String::from_utf8_lossy(e.as_bytes()).into_owned();
                self.reopen_yaml_edit(edit, &text, "the file is not valid UTF-8");
                return;
            }
        };
        if text == edit.written {
            self.set_flash("resource not changed");
            return;
        }
        let (edited_obj, edited_json) = match parse_yaml_edit(&text, &edit.kind, &edit.object) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.reopen_yaml_edit(edit, &text, &error);
                return;
            }
        };
        if edited_json == edit.original_json {
            self.set_flash("resource not changed");
            return;
        }
        let name = edit.object.metadata.name.clone().unwrap_or_default();
        let ns = edit.object.metadata.namespace.clone().unwrap_or_default();
        let plural = edit.kind.ar.plural.to_lowercase();
        let targets = [(name.clone(), ns.clone())];
        let Some(level) = self.guard("edit", &plural, &targets, ConfirmLevel::Plain) else {
            return;
        };
        let Some(level) = (if plural == "secrets" {
            self.guard("secret-edit", &plural, &targets, level)
        } else {
            Some(level)
        }) else {
            return;
        };
        let where_ns = if ns.is_empty() {
            String::new()
        } else {
            format!(" in {ns}")
        };
        let is_secret = edit.kind.ar.group.is_empty() && edit.kind.ar.kind == "Secret";
        let summary = yaml_diff_summary(&edit.original_json, &edited_json, is_secret);
        let managed = managed_by(&edit.object).map(|owner| {
            format!("⚠ Managed by {owner} — your edit will be reverted on the next reconcile.")
        });
        let update = format!("Update {} {name}{where_ns}?\n\n{summary}", trim_s(&plural));
        let label = match &managed {
            Some(warning) => format!("{warning}\n\n{update}"),
            None => update.clone(),
        };
        let kind = edit.kind.clone();
        let from_document = edit.from_document;
        self.begin_guarded(
            ConfirmAction::YamlEdit {
                kind,
                name: name.clone(),
                ns,
                object: Box::new(edited_obj),
                from_document,
            },
            label,
            level,
            name,
        );
        if from_document && matches!(self.mode, Mode::Confirm | Mode::Prompt) {
            self.confirm_return = Mode::Detail;
        }
        if self.mode == Mode::Prompt {
            let warning = managed.map(|w| format!("{w}\n\n")).unwrap_or_default();
            self.prompt_label = format!("{update}\n\n{warning}{}", self.prompt_label);
            self.popup_scroll = usize::MAX;
        }
    }

    fn reopen_yaml_edit(&mut self, mut edit: YamlEdit, text: &str, error: &str) {
        let kept: String = text
            .lines()
            .skip_while(|line| line.starts_with("# error:"))
            .map(|line| format!("{line}\n"))
            .collect();
        let error = error.replace('\n', " ");
        let written = format!("# error: {error}\n{kept}");
        if let Err(e) = create_private(&edit.path, &written) {
            self.flash_warn(&format!("resource not changed: {e}"));
            return;
        }
        edit.written = written;
        self.flash_warn(&format!("resource not changed: {error}"));
        self.pending = Some(Suspend::Shell(editor_argv(configured_editor(), &edit.path)));
        self.yaml_edit = Some(edit);
    }

    pub(super) fn apply_yaml_edit(
        &mut self,
        kind: Kind,
        name: String,
        ns: String,
        object: DynamicObject,
        from_document: bool,
    ) {
        if self.deny_readonly() {
            return;
        }
        let label = if ns.is_empty() {
            name.clone()
        } else {
            format!("{name} in {ns}")
        };
        self.note_action("edit", label);
        let singular = trim_s(&kind.ar.plural.to_lowercase()).to_string();
        let claim = self.claim_status(format!("updating {singular} {name}…"));
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let generation = self.generation;
        tokio::spawn(async move {
            let api = kind.api(client, &ns);
            let result = api
                .replace(&name, &PostParams::default(), &object)
                .await
                .map(|_| format!("{singular} {name} updated"))
                .map_err(|e| match e {
                    kube::Error::Api(status) if status.code == 409 => format!(
                        "{singular} {name} changed since it was read (409 conflict) — not updated; press e to edit again"
                    ),
                    e => format!("{singular} update failed: {e}"),
                });
            let _ = tx
                .send(Msg::YamlEditApplied {
                    generation,
                    claim,
                    from_document,
                    result,
                })
                .await;
        });
    }

    pub(super) fn yaml_edit_applied(
        &mut self,
        claim: StatusClaim,
        from_document: bool,
        result: Result<String, String>,
    ) {
        match result {
            Ok(message) => {
                self.set_claimed_status(claim, message, false);
                if from_document && self.mode == Mode::Detail && self.document_editable() {
                    let flash = (self.flash.clone(), self.flash_err);
                    self.reload_document();
                    (self.flash, self.flash_err) = flash;
                }
            }
            Err(message) => self.set_claimed_status(claim, message, true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod_kind() -> Kind {
        Kind {
            ar: ApiResource {
                group: String::new(),
                version: "v1".into(),
                api_version: "v1".into(),
                kind: "Pod".into(),
                plural: "pods".into(),
            },
            namespaced: true,
            scalable: false,
        }
    }

    fn node_kind() -> Kind {
        Kind {
            ar: ApiResource {
                group: String::new(),
                version: "v1".into(),
                api_version: "v1".into(),
                kind: "Node".into(),
                plural: "nodes".into(),
            },
            namespaced: false,
            scalable: false,
        }
    }

    fn sample_pod() -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "web",
                "namespace": "default",
                "resourceVersion": "42",
                "managedFields": [{"manager": "kubectl", "operation": "Apply"}]
            },
            "spec": {"containers": [{"name": "app", "image": "nginx:1.25"}]}
        }))
        .unwrap()
    }

    #[test]
    fn yaml_edit_document_strips_managed_fields_and_keeps_resource_version() {
        let kind = pod_kind();
        let pod = sample_pod();
        let (doc, orig) = yaml_edit_document(&kind, &pod).unwrap();
        assert!(doc.starts_with("# Edit Pod default/web\n"), "{doc}");
        assert!(!doc.contains("managedFields:"), "{doc}");
        assert!(
            doc.contains("resourceVersion: '42'") || doc.contains("resourceVersion: \"42\""),
            "{doc}"
        );
        let (parsed, canonical) = parse_yaml_edit(&doc, &kind, &pod).unwrap();
        assert_eq!(parsed.metadata.resource_version.as_deref(), Some("42"));
        assert_eq!(canonical, orig);
    }

    #[test]
    fn parse_yaml_edit_enforces_identity_and_optimistic_concurrency() {
        let kind = pod_kind();
        let pod = sample_pod();

        // Empty or non-mapping fails.
        assert!(parse_yaml_edit("# only comments\n", &kind, &pod).is_err());
        assert!(parse_yaml_edit("- item\n", &kind, &pod).is_err());

        // Renaming fails.
        let err = parse_yaml_edit(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: other\n  namespace: default\n  resourceVersion: '42'\n",
            &kind,
            &pod,
        )
        .unwrap_err();
        assert!(err.contains("metadata.name"), "{err}");

        // Changing namespace fails.
        let err = parse_yaml_edit(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: web\n  namespace: prod\n  resourceVersion: '42'\n",
            &kind,
            &pod,
        )
        .unwrap_err();
        assert!(err.contains("metadata.namespace"), "{err}");

        // Changing kind fails.
        let err = parse_yaml_edit(
            "apiVersion: v1\nkind: Service\nmetadata:\n  name: web\n  namespace: default\n  resourceVersion: '42'\n",
            &kind,
            &pod,
        )
        .unwrap_err();
        assert!(err.contains("kind cannot be changed"), "{err}");

        // Modifying resourceVersion fails.
        let err = parse_yaml_edit(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: web\n  namespace: default\n  resourceVersion: '99'\n",
            &kind,
            &pod,
        )
        .unwrap_err();
        assert!(err.contains("resourceVersion"), "{err}");

        // Omitting resourceVersion restores the original for conflict safety.
        let (restored, _) = parse_yaml_edit(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: web\n  namespace: default\nspec:\n  restartPolicy: Never\n",
            &kind,
            &pod,
        )
        .unwrap();
        assert_eq!(restored.metadata.resource_version.as_deref(), Some("42"));

        // Cluster-scoped resource rejects namespace.
        let nkind = node_kind();
        let node: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "worker-1", "resourceVersion": "7"}
        }))
        .unwrap();
        let err = parse_yaml_edit(
            "apiVersion: v1\nkind: Node\nmetadata:\n  name: worker-1\n  namespace: default\n",
            &nkind,
            &node,
        )
        .unwrap_err();
        assert!(err.contains("cluster-scoped"), "{err}");
    }

    #[test]
    fn yaml_diff_summary_redacts_secrets_and_shows_diff_for_regular_objects() {
        let orig = json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "cfg", "labels": {"env": "dev"}},
            "data": {"mode": "fast"}
        });
        let edited = json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "cfg", "labels": {"env": "prod"}},
            "data": {"mode": "safe"}
        });
        let summary = yaml_diff_summary(&orig, &edited, false);
        assert!(summary.contains("data.mode"), "{summary}");
        assert!(summary.contains("metadata.labels.env"), "{summary}");
        assert!(summary.contains("-  mode: fast"), "{summary}");
        assert!(summary.contains("+  mode: safe"), "{summary}");

        let secret_orig = json!({"data": {"token": "b2xk"}});
        let secret_edited = json!({"data": {"token": "c2VjcmV0"}});
        let secret_summary = yaml_diff_summary(&secret_orig, &secret_edited, true);
        assert!(secret_summary.contains("data.token"), "{secret_summary}");
        assert!(!secret_summary.contains("c2VjcmV0"), "{secret_summary}");
        assert!(!secret_summary.contains("b2xk"), "{secret_summary}");
    }
}
