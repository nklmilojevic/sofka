//! Redacted incident-bundle assembly for `:bundle`.
//!
//! A diagnostic bundle gathers everything sofka knows about one object — its
//! (redacted) YAML, its owner, conditions, recent events, the incident
//! explanation, the session timeline, bounded logs, and a metrics snapshot —
//! into one Markdown document for handoff between application and platform
//! teams. The redaction here is the safety-critical part: Secret data and
//! credential-looking annotations never reach the file, and the manifest spells
//! out exactly what was included and what was withheld.

use std::borrow::Cow;

use kube::core::DynamicObject;
use serde_json::Value;

pub use crate::redact::REDACTED;

/// Mask credentials in one pod log line. Replace control characters other
/// than tabs with spaces. The flag is true if credentials were masked.
pub fn clean_log_line(line: &str) -> (String, bool) {
    clean_log_line_with(line, false)
}

/// Mask credentials (and literal IP addresses when `anonymize` is true) in one
/// pod log line. Replaces control characters other than tabs with spaces.
pub fn clean_log_line_with(line: &str, anonymize: bool) -> (String, bool) {
    let redacted = if anonymize {
        crate::redact::text(line)
    } else {
        crate::redact::credentials(line)
    };
    let masked = redacted != line;
    let clean = redacted
        .chars()
        .map(|c| if c.is_control() && c != '\t' { ' ' } else { c })
        .collect();
    (clean, masked)
}

/// Redact one object's JSON in place, returning human-readable notes of what
/// was removed (for the bundle manifest). Deterministic and side-effect free.
///
/// Redacts: `managedFields` (noise), the `last-applied-configuration`
/// annotation (can embed a whole Secret), any annotation whose key looks like a
/// credential (plus credential-like text inside other annotation values),
/// literal env values with credential names or credential-like text, container
/// `command`/`args` carrying credentials, and every `data`/`stringData` value
/// in Secrets. Env vars sourced from Secrets are counted and flagged (their
/// values are references, not literals, so nothing to strip).
pub fn redact_object(kind: &str, v: &mut Value) -> Vec<String> {
    let mut notes = Vec::new();

    if let Some(md) = v.get_mut("metadata").and_then(Value::as_object_mut) {
        md.remove("managedFields");
    }
    redact_metadata_annotations(v, &mut notes);

    if kind == "Secret" {
        for field in ["data", "stringData"] {
            if let Some(obj) = v.get_mut(field).and_then(Value::as_object_mut) {
                let n = obj.len();
                for val in obj.values_mut() {
                    *val = Value::String(REDACTED.into());
                }
                if n > 0 {
                    notes.push(format!("Secret {field}: {n} value(s)"));
                }
            }
        }
    }

    let (literal_env, env_text_masked) = redact_literal_env(v);
    if literal_env > 0 {
        notes.push(format!(
            "{literal_env} literal env value(s) with credential-like names"
        ));
    }
    if env_text_masked > 0 {
        notes.push(format!(
            "{env_text_masked} literal env value(s) with credential-like text masked"
        ));
    }

    let cmd_args = redact_command_args(v);
    if cmd_args > 0 {
        notes.push(format!(
            "{cmd_args} container command/arg value(s) with credential-like text masked"
        ));
    }

    let status_msgs = redact_status_messages(v);
    if status_msgs > 0 {
        notes.push(format!(
            "{status_msgs} status message(s) with credential-like text masked"
        ));
    }

    let secret_env = count_secret_env(v);
    if secret_env > 0 {
        notes.push(format!(
            "{secret_env} env var(s) sourced from Secrets (values not included)"
        ));
    }

    notes
}

fn redact_metadata_annotations(v: &mut Value, notes: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            if let Some(md) = map.get_mut("metadata").and_then(Value::as_object_mut)
                && let Some(ann) = md.get_mut("annotations").and_then(Value::as_object_mut)
            {
                for (k, val) in ann.iter_mut() {
                    if k == "kubectl.kubernetes.io/last-applied-configuration" {
                        *val = Value::String(REDACTED.into());
                        notes.push("annotation last-applied-configuration".into());
                    } else if crate::redact::is_credential_key(k) {
                        *val = Value::String(REDACTED.into());
                        notes.push(format!("annotation {k}"));
                    } else if let Value::String(s) = val
                        && let Cow::Owned(redacted) = crate::redact::credentials(s)
                    {
                        *s = redacted;
                        notes.push(format!("annotation {k} (credential-like text masked)"));
                    }
                }
            }
            for (k, value) in map.iter_mut() {
                if k != "metadata" {
                    redact_metadata_annotations(value, notes);
                }
            }
        }
        Value::Array(arr) => {
            for value in arr {
                redact_metadata_annotations(value, notes);
            }
        }
        _ => {}
    }
}

fn redact_literal_env(v: &mut Value) -> (usize, usize) {
    let mut named = 0;
    let mut text_masked = 0;
    match v {
        Value::Object(map) => {
            if let Some(env) = map.get_mut("env").and_then(Value::as_array_mut) {
                for entry in env {
                    let is_cred = entry
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(crate::redact::is_credential_key);
                    if let Some(value) = entry.get_mut("value") {
                        if is_cred && !value.is_null() {
                            *value = Value::String(REDACTED.into());
                            named += 1;
                        } else if let Value::String(s) = value
                            && let Cow::Owned(redacted) = crate::redact::credentials(s)
                        {
                            *s = redacted;
                            text_masked += 1;
                        }
                    }
                }
            }
            for (k, value) in map.iter_mut() {
                if k != "env" {
                    let (n, m) = redact_literal_env(value);
                    named += n;
                    text_masked += m;
                }
            }
        }
        Value::Array(arr) => {
            for value in arr {
                let (n, m) = redact_literal_env(value);
                named += n;
                text_masked += m;
            }
        }
        _ => {}
    }
    (named, text_masked)
}

fn redact_command_args(v: &mut Value) -> usize {
    let mut masked = 0;
    match v {
        Value::Object(map) => {
            for field in ["command", "args"] {
                if let Some(arr) = map.get_mut(field).and_then(Value::as_array_mut) {
                    let mut redact_next = false;
                    for item in arr.iter_mut() {
                        let Some(s) = item.as_str().map(str::to_owned) else {
                            redact_next = false;
                            continue;
                        };
                        if redact_next {
                            redact_next = false;
                            if !s.is_empty() && !s.starts_with('-') {
                                *item = Value::String(REDACTED.into());
                                masked += 1;
                                continue;
                            }
                        }
                        if let Cow::Owned(redacted) = crate::redact::credentials(&s) {
                            *item = Value::String(redacted);
                            masked += 1;
                        }
                        if crate::redact::is_credential_cli_flag(&s) {
                            redact_next = true;
                        }
                    }
                }
            }
            for (k, value) in map.iter_mut() {
                if k != "command" && k != "args" {
                    masked += redact_command_args(value);
                }
            }
        }
        Value::Array(arr) => {
            for value in arr {
                masked += redact_command_args(value);
            }
        }
        _ => {}
    }
    masked
}

fn redact_status_messages(v: &mut Value) -> usize {
    let Some(status) = v.get_mut("status") else {
        return 0;
    };
    return walk(status);

    fn walk(v: &mut Value) -> usize {
        let mut masked = 0;
        match v {
            Value::Object(map) => {
                for (k, value) in map.iter_mut() {
                    if matches!(k.as_str(), "message" | "reason")
                        && let Value::String(s) = value
                        && let Cow::Owned(redacted) = crate::redact::credentials(s)
                    {
                        *s = redacted;
                        masked += 1;
                    } else {
                        masked += walk(value);
                    }
                }
            }
            Value::Array(arr) => {
                for value in arr {
                    masked += walk(value);
                }
            }
            _ => {}
        }
        masked
    }
}

/// Count `env[*].valueFrom.secretKeyRef` across every container list in a pod
/// (or pod-template) spec, at any nesting depth.
fn count_secret_env(v: &Value) -> usize {
    let mut n = 0;
    walk(v, &mut n);
    return n;

    fn walk(v: &Value, n: &mut usize) {
        match v {
            Value::Object(map) => {
                if map.get("env").is_some_and(Value::is_array) {
                    for e in map["env"].as_array().unwrap() {
                        if e.pointer("/valueFrom/secretKeyRef").is_some() {
                            *n += 1;
                        }
                    }
                }
                for val in map.values() {
                    walk(val, n);
                }
            }
            Value::Array(arr) => {
                for val in arr {
                    walk(val, n);
                }
            }
            _ => {}
        }
    }
}

/// Redact an object and render it as YAML lines, plus the redaction notes.
/// `kind` seeds Secret detection when the object carries no `kind` of its own.
pub fn redact_to_yaml(obj: &DynamicObject, kind: &str) -> (Vec<String>, Vec<String>) {
    let mut v = serde_json::to_value(obj).unwrap_or(Value::Null);
    let effective_kind = if kind.is_empty() {
        v.get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        kind.to_string()
    };
    let notes = redact_object(&effective_kind, &mut v);
    let yaml = serde_yaml::to_string(&v).unwrap_or_else(|e| format!("# error: {e}"));
    (yaml.lines().map(String::from).collect(), notes)
}

/// A Markdown document builder for the bundle. Sections are appended in order;
/// [`Self::finish`] returns the full text.
#[derive(Default)]
pub struct Doc {
    out: String,
}

impl Doc {
    pub fn new(title: &str) -> Self {
        let mut d = Doc::default();
        d.out.push_str(&format!("# {title}\n"));
        d
    }

    /// A `key: value` metadata line (used for the header block).
    pub fn field(&mut self, key: &str, value: &str) {
        self.out.push_str(&format!("- **{key}:** {value}\n"));
    }

    /// A `## heading`.
    pub fn heading(&mut self, h: &str) {
        self.out.push_str(&format!("\n## {h}\n\n"));
    }

    /// A bullet list; renders a `_none_` placeholder when empty.
    pub fn bullets(&mut self, items: &[String]) {
        if items.is_empty() {
            self.out.push_str("_none_\n");
            return;
        }
        for i in items {
            self.out.push_str(&format!("- {i}\n"));
        }
    }

    /// A fenced code block; renders a `_none_` placeholder when empty.
    pub fn code(&mut self, lang: &str, lines: &[String]) {
        if lines.is_empty() {
            self.out.push_str("_none_\n");
            return;
        }
        let max_run = lines
            .iter()
            .map(|l| longest_backtick_run(l))
            .max()
            .unwrap_or(0);
        let fence = "`".repeat(max_run.max(2) + 1);
        self.out.push_str(&format!("{fence}{lang}\n"));
        for l in lines {
            self.out.push_str(l);
            self.out.push('\n');
        }
        self.out.push_str(&format!("{fence}\n"));
    }

    pub fn finish(self) -> String {
        self.out
    }
}

fn longest_backtick_run(s: &str) -> usize {
    let mut max_run = 0;
    let mut cur = 0;
    for b in s.bytes() {
        if b == b'`' {
            cur += 1;
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }
    max_run
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clean_log_line_masks_credentials_and_escapes() {
        let (clean, masked) = clean_log_line("Authorization: Bearer abc.def.ghi");
        assert!(masked);
        assert!(!clean.contains("abc.def.ghi"));
        assert!(clean.contains(REDACTED));

        let (clean, masked) = clean_log_line("\x1b[31mred\x1b[0m\r\0\t");
        assert_eq!(clean, " [31mred [0m  \t");
        assert!(!masked);
        assert_eq!(
            clean_log_line("connected to 10.0.0.1\tOK"),
            ("connected to 10.0.0.1\tOK".into(), false)
        );
        let (anon, masked) = clean_log_line_with("connected to 10.0.0.1\tOK", true);
        assert!(masked);
        assert_eq!(anon, format!("connected to {REDACTED}\tOK"));
    }

    #[test]
    fn redact_object_masks_credential_named_literal_env() {
        let mut v = json!({
            "kind": "Deployment",
            "spec": {"template": {"spec": {"containers": [{"env": [
                {"name": "DB_PASSWORD", "value": "hunter2"},
                {"name": "LOG_LEVEL", "value": "debug"},
                {"name": "API_TOKEN", "valueFrom": {"secretKeyRef": {
                    "name": "creds", "key": "token"
                }}},
                {"name": "PASSWORD", "value": 42},
                {"name": "DATABASE_URL", "value": "postgres://admin:s3cr3t@db.internal:5432/app"},
                {"name": "REDIS_URI", "value": "redis://:p@ssword@redis:6379/0"}
            ]}]}}}
        });
        let notes = redact_object("Deployment", &mut v);
        let env = &v["spec"]["template"]["spec"]["containers"][0]["env"];
        assert_eq!(env[0]["value"], REDACTED);
        assert_eq!(env[1]["value"], "debug");
        assert_eq!(env[2]["valueFrom"]["secretKeyRef"]["name"], "creds");
        assert_eq!(env[3]["value"], REDACTED);
        assert_eq!(
            env[4]["value"],
            format!("postgres://{REDACTED}@db.internal:5432/app")
        );
        assert_eq!(env[5]["value"], format!("redis://{REDACTED}@redis:6379/0"));
        assert!(!v.to_string().contains("hunter2"));
        assert!(!v.to_string().contains("s3cr3t"));
        assert!(!v.to_string().contains("p@ssword"));
        assert!(notes.contains(&"2 literal env value(s) with credential-like names".into()));
        assert!(notes.contains(&"2 literal env value(s) with credential-like text masked".into()));
        assert!(notes.iter().any(|note| note.contains("1 env var(s)")));
    }

    #[test]
    fn redact_object_masks_container_commands_args_and_annotation_values() {
        let mut v = json!({
            "kind": "Deployment",
            "metadata": {
                "name": "app",
                "annotations": {
                    "example.com/webhook": "https://user:topsecret@hooks.example.com/in",
                    "harmless": "keep-me"
                }
            },
            "spec": {
                "template": {
                    "metadata": {
                        "annotations": {
                            "example.com/header": "Authorization: Bearer tok-xyz"
                        }
                    },
                    "spec": {
                        "containers": [{
                            "name": "app",
                            "command": ["sh", "-c", "curl https://u:pw@api.example.com"],
                            "args": [
                                "--password=inline-pw",
                                "--token", "split-token",
                                "--enable-bootstrap-token-auth", "true",
                                "keep-this-arg"
                            ]
                        }]
                    }
                }
            }
        });
        let notes = redact_object("Deployment", &mut v);
        let dumped = v.to_string();
        for secret in ["topsecret", "tok-xyz", "u:pw", "inline-pw", "split-token"] {
            assert!(!dumped.contains(secret), "{secret} leaked in {dumped}");
        }
        assert!(dumped.contains("keep-me"));
        assert!(dumped.contains("keep-this-arg"));
        assert!(dumped.contains("--enable-bootstrap-token-auth"));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("container command/arg value(s)")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("annotation example.com/webhook")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("annotation example.com/header")),
            "{notes:?}"
        );
    }

    #[test]
    fn doc_code_uses_fence_longer_than_contained_backticks() {
        let mut d = Doc::new("bundle");
        d.code("text", &["normal line".into(), "```injected".into()]);
        let out = d.finish();
        assert!(
            out.contains("````text\nnormal line\n```injected\n````\n"),
            "{out}"
        );

        let mut d2 = Doc::new("bundle");
        d2.code("text", &["````four".into()]);
        let out2 = d2.finish();
        assert!(out2.contains("`````text\n````four\n`````\n"), "{out2}");
    }

    #[test]
    fn redacts_secret_data_and_stringdata() {
        let mut v = json!({
            "kind": "Secret",
            "metadata": {"name": "creds"},
            "data": {"password": "aHVudGVyMg==", "user": "YWRtaW4="},
            "stringData": {"token": "plain-text-token"}
        });
        let notes = redact_object("Secret", &mut v);
        assert_eq!(v["data"]["password"], REDACTED);
        assert_eq!(v["data"]["user"], REDACTED);
        assert_eq!(v["stringData"]["token"], REDACTED);
        // The literal secret values must be gone from the serialized form.
        let dumped = v.to_string();
        assert!(!dumped.contains("aHVudGVyMg=="), "{dumped}");
        assert!(!dumped.contains("plain-text-token"), "{dumped}");
        assert!(notes.iter().any(|n| n.contains("data: 2")));
        assert!(notes.iter().any(|n| n.contains("stringData: 1")));
    }

    #[test]
    fn redacts_credential_annotations_and_last_applied() {
        let mut v = json!({
            "kind": "ConfigMap",
            "metadata": {"name": "cm", "annotations": {
                "kubectl.kubernetes.io/last-applied-configuration": "{\"data\":{\"x\":\"y\"}}",
                "example.com/api-token": "abc123",
                "harmless": "keep-me"
            }}
        });
        let notes = redact_object("ConfigMap", &mut v);
        let ann = &v["metadata"]["annotations"];
        assert_eq!(
            ann["kubectl.kubernetes.io/last-applied-configuration"],
            REDACTED
        );
        assert_eq!(ann["example.com/api-token"], REDACTED);
        assert_eq!(ann["harmless"], "keep-me", "non-credential kept");
        assert!(notes.iter().any(|n| n.contains("last-applied")));
    }

    #[test]
    fn drops_managed_fields_and_counts_secret_env() {
        let mut v = json!({
            "kind": "Pod",
            "metadata": {"name": "p", "managedFields": [{"manager": "kubelet"}]},
            "spec": {"containers": [{"name": "c", "env": [
                {"name": "PW", "valueFrom": {"secretKeyRef": {"name": "s", "key": "pw"}}},
                {"name": "PLAIN", "value": "hi"}
            ]}]}
        });
        let notes = redact_object("Pod", &mut v);
        assert!(v["metadata"].get("managedFields").is_none());
        assert!(notes.iter().any(|n| n.contains("1 env var")), "{notes:?}");
    }

    #[test]
    fn non_secret_data_is_not_touched() {
        let mut v = json!({
            "kind": "ConfigMap",
            "metadata": {"name": "cm"},
            "data": {"key": "value"}
        });
        redact_object("ConfigMap", &mut v);
        assert_eq!(v["data"]["key"], "value", "ConfigMap data is plain config");
    }

    #[test]
    fn doc_renders_sections_and_placeholders() {
        let mut d = Doc::new("incident");
        d.field("resource", "pods/api");
        d.heading("Events");
        d.bullets(&[]);
        d.heading("YAML");
        d.code("yaml", &["kind: Pod".into()]);
        let out = d.finish();
        assert!(out.starts_with("# incident\n"));
        assert!(out.contains("**resource:** pods/api"));
        assert!(out.contains("## Events\n\n_none_"));
        assert!(out.contains("```yaml\nkind: Pod\n```"));
    }
}
