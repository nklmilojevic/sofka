use super::*;

use super::explain::gather_evidence;
use crate::bundle::{Doc, redact_to_yaml};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_BUNDLE_LOG_BYTES: i64 = 1024 * 1024;
const MAX_BUNDLE_NAME_BYTES: usize = 200;

impl App {
    /// `:bundle` — assemble a redacted incident bundle for the selected object
    /// (its YAML, owner, conditions, events, explanation, timeline, bounded
    /// logs, and a metrics snapshot), gathered off-thread and previewed before
    /// it can be saved with `:bundle-save`.
    pub(super) fn open_bundle(&mut self) {
        if self.kind.is_none() {
            self.flash_warn("select a resource first");
            return;
        }
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            self.flash_warn("bundle is not available for Helm releases");
            return;
        }
        let Some(obj) = self.selected_ref().cloned() else {
            self.flash_warn("no selection for bundle");
            return;
        };

        // In-memory pieces gathered on the main thread.
        let rk = self.key_of(&obj);
        let plural = self.kind_plural.clone();
        let timeline: Vec<String> = self
            .timeline
            .entries(self.view_plural(), &rk)
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| format!("{}  {}", crate::timeline::clock(e.at), e.text))
                    .collect()
            })
            .unwrap_or_default();
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let metric_key = if ns.is_empty() {
            name.clone()
        } else {
            format!("{ns}/{name}")
        };
        let metrics = self.metrics.get(&metric_key).copied();

        let kind = self.kind.clone().unwrap();
        let kind_name = kind.ar.kind.clone();
        let context = self.cluster.context.clone();
        let cluster = self.cluster.cluster_name.clone();
        let anonymize = self.bundle_cfg.anonymize;
        let log_lines = self.bundle_cfg.log_lines.max(0);
        let max_pods = self.bundle_cfg.max_pods;

        // Resolve the kinds the gather task needs up front (needs cluster state).
        let pods_kind = self.cluster.resolve("pods").map(|k| (k.ar, k.namespaced));
        let events_kind = self.cluster.resolve("events").map(|k| (k.ar, k.namespaced));
        let owner_ref = obj
            .metadata
            .owner_references
            .as_ref()
            .and_then(|o| o.first())
            .cloned();
        let owner_kind = owner_ref
            .as_ref()
            .and_then(|o| {
                let group = o.api_version.split_once('/').map_or("", |(g, _)| g);
                self.cluster.resolve_in_group(&o.kind, group)
            })
            .map(|k| (k.ar, k.namespaced));

        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let claim = self.claim_status(format!("assembling bundle for {name}…"));

        tokio::spawn(async move {
            let ts = k8s_openapi::jiff::Timestamp::now();

            // ---- gather -----------------------------------------------------
            let mut warn = None;
            let gathered = gather_evidence(
                &client,
                &plural,
                &obj,
                pods_kind.as_ref().map(|(ar, nsd)| (ar, *nsd)),
                events_kind.as_ref().map(|(ar, nsd)| (ar, *nsd)),
                &mut warn,
            )
            .await;
            let evidence = gathered.evidence(&kind_name, &plural, &obj);
            let mut findings = crate::explain::explain(&evidence);
            prepend_warn_finding(&mut findings, warn);

            let owner = match (&owner_ref, &owner_kind) {
                (Some(oref), Some((ar, nsd))) => {
                    let api = crate::k8s::dynamic_api(client.clone(), ar, *nsd, &ns);
                    api.get(&oref.name).await.ok().map(|mut o| {
                        o.types = Some(TypeMeta {
                            api_version: ar.api_version.clone(),
                            kind: oref.kind.clone(),
                        });
                        (oref.kind.clone(), o)
                    })
                }
                _ => None,
            };

            // Bounded logs for the default container of up to `max_pods` pods.
            let mut log_blocks: Vec<(String, Vec<String>)> = Vec::new();
            let mut masked_log_lines = 0;
            if log_lines > 0 {
                for pod in gathered.pods.iter().take(max_pods) {
                    let pname = pod.metadata.name.clone().unwrap_or_default();
                    let pns = pod.metadata.namespace.clone().unwrap_or(ns.clone());
                    let container = default_container(pod);
                    let api: Api<k8s_openapi::api::core::v1::Pod> =
                        Api::namespaced(client.clone(), &pns);
                    let lp = LogParams {
                        container,
                        tail_lines: Some(log_lines),
                        limit_bytes: Some(MAX_BUNDLE_LOG_BYTES),
                        timestamps: true,
                        ..Default::default()
                    };
                    let lines = match api.logs(&pname, &lp).await {
                        Ok(text) => text
                            .lines()
                            .map(|line| {
                                let (clean, masked) =
                                    crate::bundle::clean_log_line_with(line, anonymize);
                                masked_log_lines += usize::from(masked);
                                clean
                            })
                            .collect(),
                        Err(e) => {
                            let (clean, masked) = crate::bundle::clean_log_line_with(
                                &format!("(logs unavailable: {e})"),
                                anonymize,
                            );
                            masked_log_lines += usize::from(masked);
                            vec![clean]
                        }
                    };
                    log_blocks.push((pname, lines));
                }
            }

            // ---- render -----------------------------------------------------
            let title = format!("Diagnostic bundle — {kind_name}/{name}");
            let (ctx_shown, cluster_shown) = if anonymize {
                ("«anonymized»".to_string(), "«anonymized»".to_string())
            } else {
                (context, cluster)
            };
            let mut doc = Doc::new(&title);
            doc.field("sofka", &format!("v{VERSION}"));
            doc.field("collected", &ts.to_string());
            doc.field("context", &ctx_shown);
            doc.field("cluster", &cluster_shown);
            doc.field(
                "namespace",
                if ns.is_empty() {
                    "(cluster-scoped)"
                } else {
                    &ns
                },
            );
            doc.field("resource", &format!("{kind_name}/{name}"));

            // Redact the primary object and (if any) its owner, collecting notes.
            let mut typed = obj.clone();
            typed.types = Some(TypeMeta {
                api_version: kind.ar.api_version.clone(),
                kind: kind_name.clone(),
            });
            let (obj_yaml, mut redactions) = redact_to_yaml(&typed, &kind_name);
            let (explanation_lines, masked_explanation) =
                redact_lines(render_findings(&findings), anonymize);
            let (event_lines, masked_events) = redact_lines(
                format_event_lines(&gathered.events, gathered.events_v1),
                anonymize,
            );
            let (timeline_lines, masked_timeline) = redact_lines(timeline, anonymize);

            if masked_log_lines > 0 {
                if anonymize {
                    redactions.push(format!(
                        "{masked_log_lines} log line(s) with credential-like text or IP addresses masked"
                    ));
                } else {
                    redactions.push(format!(
                        "{masked_log_lines} log line(s) with credential-like text masked"
                    ));
                }
            }
            if masked_explanation > 0 {
                redactions.push(format!(
                    "{masked_explanation} explanation line(s) with sensitive text masked"
                ));
            }
            if masked_events > 0 {
                redactions.push(format!(
                    "{masked_events} event line(s) with sensitive text masked"
                ));
            }
            if masked_timeline > 0 {
                redactions.push(format!(
                    "{masked_timeline} timeline line(s) with sensitive text masked"
                ));
            }
            let owner_rendered = owner.as_ref().map(|(ok, oobj)| {
                let (y, notes) = redact_to_yaml(oobj, ok);
                redactions.extend(notes.into_iter().map(|n| format!("owner: {n}")));
                (
                    ok.clone(),
                    oobj.metadata.name.clone().unwrap_or_default(),
                    y,
                )
            });

            // Manifest: what's included, then what was redacted.
            let mut manifest = vec![
                format!("resource YAML ({kind_name}/{name})"),
                match &owner_rendered {
                    Some((ok, oname, _)) => format!("owner ({ok}/{oname})"),
                    None => "owner: none".into(),
                },
                format!("{} related pod(s)", gathered.pods.len()),
                format!("{} event(s)", gathered.events.len()),
                format!("{} explanation finding(s)", findings.len()),
                format!("{} timeline entry(ies)", timeline_lines.len()),
                format!(
                    "logs from {} pod(s) (≤{log_lines} lines each)",
                    log_blocks.len()
                ),
                match metrics {
                    Some(_) => "metrics snapshot".into(),
                    None => "metrics: none".into(),
                },
            ];
            if anonymize {
                manifest.push(
                    "context/cluster anonymized; IP addresses masked in logs, events, explanation, and timeline"
                        .into(),
                );
            }

            doc.heading("Manifest — included");
            doc.bullets(&manifest);
            doc.heading("Manifest — redacted");
            if redactions.is_empty() {
                redactions.push(
                    "no known credential fields found; ConfigMap data and container args are included as-is, review before sharing".into(),
                );
            } else {
                redactions.push(
                    "ConfigMap data and free-form fields may still contain sensitive values — review before sharing".into(),
                );
            }
            doc.bullets(&redactions);

            doc.heading("Explanation");
            doc.code("text", &explanation_lines);

            if let Some((_, _, y)) = &owner_rendered {
                doc.heading("Owner");
                doc.code("yaml", y);
            }

            doc.heading("Resource");
            doc.code("yaml", &obj_yaml);

            doc.heading("Events");
            doc.code("text", &event_lines);

            doc.heading("Timeline (session-local)");
            doc.code("text", &timeline_lines);

            doc.heading("Metrics");
            doc.code(
                "text",
                &match metrics {
                    Some((cpu, mem)) => {
                        vec![format!("cpu: {cpu}m"), format!("memory: {mem} bytes")]
                    }
                    None => Vec::new(),
                },
            );

            for (pod, lines) in &log_blocks {
                doc.heading(&format!("Logs — {pod}"));
                doc.code("text", lines);
            }

            let text = doc.finish();
            let filename = bundle_filename(&kind_name, &name, ts.as_second());

            let _ = tx
                .send(Msg::Bundle {
                    generation: genr,
                    claim,
                    title,
                    text,
                    filename,
                })
                .await;
        });
    }

    /// `:bundle-save`: write the previewed bundle to a private file in `save_dir`.
    pub(super) fn save_bundle(&mut self) {
        let Some((filename, text)) = self.pending_bundle.clone() else {
            self.flash_warn("no bundle to save — run :bundle first");
            return;
        };
        let stem = filename
            .strip_suffix(".md")
            .unwrap_or(&filename)
            .to_string();
        let save_dir = self.save_dir.clone();
        // Claimed like every other async result, which needs a progress
        // message to own — the write is quick, but the bar is shared.
        let claim = self.claim_status("saving bundle…");
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                super::actions::write_saved(save_dir.as_deref(), &stem, "md", &text)
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = tx
                .send(Msg::BundleSaved {
                    generation: genr,
                    claim,
                    result,
                })
                .await;
        });
    }
}

fn redact_lines(lines: Vec<String>, anonymize: bool) -> (Vec<String>, usize) {
    let mut masked = 0;
    let out = lines
        .into_iter()
        .map(|line| {
            let redacted = if anonymize {
                crate::redact::text(&line)
            } else {
                crate::redact::credentials(&line)
            };
            if redacted != line {
                masked += 1;
                redacted.into_owned()
            } else {
                line
            }
        })
        .collect();
    (out, masked)
}

fn bundle_filename(kind_name: &str, name: &str, ts_second: i64) -> String {
    let mut safe = String::new();
    for c in format!("{kind_name}-{name}")
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
    {
        // Cap the stem so the final filename stays within 255 bytes even after
        // `write_saved` appends a collision suffix (`-100.md`).
        if safe.len() + c.len_utf8() > MAX_BUNDLE_NAME_BYTES {
            break;
        }
        safe.push(c);
    }
    format!("sofka-bundle-{safe}-{ts_second}.md")
}

/// Render explanation findings as indented plain-text lines for the bundle.
fn render_findings(findings: &[crate::explain::Finding]) -> Vec<String> {
    if findings.is_empty() {
        return vec!["(healthy — nothing to explain)".into()];
    }
    findings
        .iter()
        .map(|f| format!("{}{}", "  ".repeat(f.indent as usize), f.text))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    fn run_palette(app: &mut App, cmd: &str) {
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE))
            .unwrap();
        for ch in cmd.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
                .unwrap();
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
    }

    async fn recv_bundle(rx: &mut mpsc::Receiver<Msg>) -> Msg {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let msg = rx.recv().await.expect("channel closed");
                if matches!(msg, Msg::Bundle { .. }) {
                    break msg;
                }
            }
        })
        .await
        .expect("bundle did not report")
    }

    #[test]
    fn bundle_filename_caps_length_at_or_below_255_bytes() {
        let long_name = "a".repeat(300);
        let name = bundle_filename("CustomResourceDefinition", &long_name, i64::MAX);
        assert!(name.len() <= 255 - 4, "len={}", name.len());
        assert!(name.starts_with("sofka-bundle-"));
        assert!(name.ends_with(".md"));

        let multibyte = "é".repeat(200);
        let utf8_name = bundle_filename("Pod", &multibyte, 1_700_000_000);
        assert!(utf8_name.len() <= 255 - 4, "len={}", utf8_name.len());
    }

    #[tokio::test]
    async fn bundle_redacts_events_explanation_timeline_log_errors_and_caps_log_bytes() {
        for anonymize in [false, true] {
            let (tx, mut rx) = mpsc::channel(256);
            let mut app = App::new(Cluster::fake(), tx);
            app.bundle_cfg.anonymize = anonymize;
            app.switch_kind("pods");

            let pod1: DynamicObject = serde_json::from_value(json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "api", "namespace": "default"},
                "spec": {"containers": [{"name": "app", "args": ["--password=arg-secret"]}]},
                "status": {
                    "phase": "Running",
                    "conditions": [{"type": "Ready", "status": "True"}]
                }
            }))
            .unwrap();
            let genr = app.generation;
            app.handle_msg(Msg::Applied {
                generation: genr,
                key: crate::store::row_key(&pod1),
                obj: Box::new(pod1),
            });

            // Trigger a timeline transition and an unhealthy explanation with both
            // a credential and an IP address.
            let pod2: DynamicObject = serde_json::from_value(json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "api", "namespace": "default"},
                "spec": {"containers": [{"name": "app", "args": ["--password=arg-secret"]}]},
                "status": {
                    "phase": "Failed",
                    "conditions": [{
                        "type": "Ready",
                        "status": "False",
                        "reason": "dial 10.40.0.3 token=cond-secret",
                        "message": "https://user:explain-secret@10.40.0.4:6443/api"
                    }],
                    "containerStatuses": [{
                        "name": "app",
                        "ready": false,
                        "state": {"waiting": {
                            "reason": "CrashLoopBackOff",
                            "message": "https://user:explain-secret@10.40.0.4:6443/api"
                        }}
                    }]
                }
            }))
            .unwrap();
            app.handle_msg(Msg::Applied {
                generation: genr,
                key: crate::store::row_key(&pod2),
                obj: Box::new(pod2),
            });
            app.table_state.select(Some(0));

            let log_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let queries_capture = Arc::clone(&log_queries);
            app.cluster.client = kube::Client::new(
                tower::service_fn(move |request: http::Request<kube::client::Body>| {
                    let path = request.uri().path().to_string();
                    let query = request.uri().query().unwrap_or("").to_string();
                    let queries_capture = Arc::clone(&queries_capture);
                    async move {
                        let (status, body) = if path.ends_with("/log") {
                            queries_capture.lock().unwrap().push(query);
                            (
                                500,
                                json!({
                                    "kind": "Status",
                                    "apiVersion": "v1",
                                    "status": "Failure",
                                    "message": "proxy https://admin:logerr-secret@10.40.0.5:8443/log failed ```break",
                                    "reason": "InternalError",
                                    "code": 500
                                })
                                .to_string(),
                            )
                        } else if path.ends_with("/events") {
                            (
                                200,
                                json!({
                                    "apiVersion": "v1",
                                    "kind": "EventList",
                                    "items": [{
                                        "apiVersion": "v1",
                                        "kind": "Event",
                                        "metadata": {"name": "ev1", "namespace": "default"},
                                        "involvedObject": {"kind": "Pod", "name": "api", "namespace": "default"},
                                        "type": "Warning",
                                        "reason": "Failed",
                                        "message": "from 10.40.0.6 Authorization: Bearer evt-secret"
                                    }]
                                })
                                .to_string(),
                            )
                        } else {
                            (
                                404,
                                json!({"kind": "Status", "apiVersion": "v1",
                                    "status": "Failure", "reason": "NotFound", "code": 404})
                                .to_string(),
                            )
                        };
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .status(status)
                                .body(http_body_util::Full::new(hyper::body::Bytes::from(body)))
                                .unwrap(),
                        )
                    }
                }),
                "default",
            );

            run_palette(&mut app, "bundle");
            let msg = recv_bundle(&mut rx).await;
            app.handle_msg(msg);
            assert_eq!(app.mode, Mode::Detail);

            let (filename, text) = app.pending_bundle.as_ref().unwrap();
            assert!(filename.len() <= 255);

            // Log request includes limitBytes cap.
            let queries = log_queries.lock().unwrap();
            assert!(
                queries
                    .iter()
                    .any(|q| q.contains(&format!("limitBytes={MAX_BUNDLE_LOG_BYTES}"))),
                "expected limitBytes in log query: {queries:?}"
            );

            // Credentials never leak in any section.
            for secret in [
                "arg-secret",
                "cond-secret",
                "explain-secret",
                "logerr-secret",
                "evt-secret",
            ] {
                assert!(!text.contains(secret), "{secret} leaked:\n{text}");
            }

            // Manual-review disclaimer is always emitted even when redactions are non-empty.
            assert!(
                text.contains("review before sharing"),
                "missing manual-review disclaimer:\n{text}"
            );

            // Triple backticks inside error line do not break out of the code fence.
            assert!(
                text.contains("````text\n"),
                "expected 4-backtick fence:\n{text}"
            );

            // IPs in Explanation, Events, Timeline, and Logs are masked when anonymize = true.
            let section = |heading: &str| -> &str {
                let marker = format!("\n## {heading}\n");
                let start = text
                    .find(&marker)
                    .unwrap_or_else(|| panic!("missing section {heading}:\n{text}"));
                let rest = &text[start + marker.len()..];
                match rest.find("\n## ") {
                    Some(end) => &rest[..end],
                    None => rest,
                }
            };
            let explanation = section("Explanation");
            let events = section("Events");
            let timeline_sec = section("Timeline (session-local)");
            let logs_sec = section("Logs — api");
            if anonymize {
                for (name, body, ip) in [
                    ("Explanation", explanation, "10.40.0.6"),
                    ("Events", events, "10.40.0.6"),
                    ("Timeline", timeline_sec, "10.40.0.3"),
                    ("Logs", logs_sec, "10.40.0.5"),
                ] {
                    assert!(
                        body.contains(crate::bundle::REDACTED),
                        "expected redaction marker in {name}:\n{body}"
                    );
                    assert!(!body.contains(ip), "{ip} leaked in {name}:\n{body}");
                }
            } else {
                assert!(explanation.contains("10.40.0.6"), "{explanation}");
                assert!(
                    explanation.contains(crate::bundle::REDACTED),
                    "{explanation}"
                );
                assert!(events.contains("10.40.0.6"), "{events}");
                assert!(events.contains(crate::bundle::REDACTED), "{events}");
                assert!(timeline_sec.contains("10.40.0.3"), "{timeline_sec}");
                assert!(
                    timeline_sec.contains(crate::bundle::REDACTED),
                    "{timeline_sec}"
                );
                assert!(logs_sec.contains("10.40.0.5"), "{logs_sec}");
                assert!(logs_sec.contains(crate::bundle::REDACTED), "{logs_sec}");
            }
        }
    }
}
