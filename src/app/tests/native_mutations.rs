use super::*;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
}

fn type_and_enter(app: &mut App, text: &str) {
    type_text(app, text);
    app.handle_key(press(KeyCode::Enter)).unwrap();
}

fn run_palette(app: &mut App, cmd: &str) {
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    assert_eq!(app.mode, Mode::Command);
    type_and_enter(app, cmd);
}

#[derive(Debug)]
struct RecordedReq {
    method: http::Method,
    path: String,
    content_type: Option<String>,
    body: Vec<u8>,
}

fn mock_client(
    app: &mut App,
    responder: impl Fn(&http::Method, &str, &[u8]) -> (u16, Value) + Send + Sync + 'static,
) -> mpsc::UnboundedReceiver<RecordedReq> {
    let (sent, rx) = mpsc::unbounded_channel();
    let responder = Arc::new(responder);
    app.cluster.client = kube::Client::new(
        tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let sent = sent.clone();
            let responder = responder.clone();
            async move {
                let method = req.method().clone();
                let path = req.uri().path().to_string();
                let content_type = req
                    .headers()
                    .get(http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(String::from);
                let body = req.into_body().collect_bytes().await.unwrap().to_vec();
                let (status, resp) = responder(&method, &path, &body);
                sent.send(RecordedReq {
                    method,
                    path,
                    content_type,
                    body,
                })
                .unwrap();
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .status(status)
                        .body(http_body_util::Full::new(hyper::body::Bytes::from(
                            resp.to_string(),
                        )))
                        .unwrap(),
                )
            }
        }),
        "default",
    );
    rx
}

fn drain_messages(app: &mut App, rx: &mut Receiver<Msg>) {
    while let Ok(msg) = rx.try_recv() {
        app.handle_msg(msg);
    }
}

async fn recv_msg_matching(
    app: &mut App,
    rx: &mut Receiver<Msg>,
    mut pred: impl FnMut(&App) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !pred(app) {
            let msg = rx.recv().await.expect("channel open");
            app.handle_msg(msg);
        }
    })
    .await
    .expect("timed out waiting for expected app state");
}

async fn next_req(
    reqs: &mut mpsc::UnboundedReceiver<RecordedReq>,
    method: http::Method,
) -> RecordedReq {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let req = reqs.recv().await.expect("request channel open");
            if req.method == method {
                return req;
            }
        }
    })
    .await
    .expect("timed out waiting for HTTP request")
}

// =========================================================================
// 1. Native YAML `edit`
// =========================================================================

#[tokio::test]
async fn native_yaml_edit_fetches_live_strips_managed_fields_and_replaces_with_rv() {
    let (mut app, mut rx) = test_app();
    app.cluster
        .register_kind("", "ConfigMap", "configmaps", true);
    app.switch_kind("configmaps");
    let live = json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {
            "name": "app-cfg",
            "namespace": "default",
            "resourceVersion": "17",
            "managedFields": [{"manager": "kubectl", "operation": "Apply"}]
        },
        "data": {"mode": "dev"}
    });
    apply(&mut app, live.clone());
    app.table_state.select(Some(0));

    let live_resp = live.clone();
    let mut reqs = mock_client(&mut app, move |method, _, _| match *method {
        http::Method::GET => (200, live_resp.clone()),
        http::Method::PUT => (200, live_resp.clone()),
        _ => (500, json!({"status": "Failure"})),
    });

    app.handle_key(press(KeyCode::Char('e'))).unwrap();
    let get = tokio::time::timeout(Duration::from_secs(2), reqs.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(get.method, http::Method::GET);
    assert_eq!(get.path, "/api/v1/namespaces/default/configmaps/app-cfg");

    recv_msg_matching(&mut app, &mut rx, |app| app.pending.is_some()).await;
    let path = std::path::PathBuf::from(edit_argv(&mut app).last().unwrap());
    assert_eq!(path.file_name().unwrap(), "resource.yaml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "temp YAML file must be 0o600");
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "temp edit dir must be 0o700");
    }
    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(!contents.contains("managedFields:"), "{contents}");
    assert!(contents.contains("resourceVersion"), "{contents}");

    let edited = contents.replace("mode: dev", "mode: prod");
    close_yaml_editor(&mut app, &path, &edited);
    assert!(!path.exists(), "temp file must be deleted on close");
    assert!(!path.parent().unwrap().exists(), "temp dir must be deleted");
    assert_eq!(app.mode, Mode::Confirm);
    assert!(
        app.confirm_label.contains("data.mode"),
        "{}",
        app.confirm_label
    );
    assert!(
        app.confirm_label.contains("-  mode: dev"),
        "{}",
        app.confirm_label
    );
    assert!(
        app.confirm_label.contains("+  mode: prod"),
        "{}",
        app.confirm_label
    );

    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    let put = tokio::time::timeout(Duration::from_secs(2), reqs.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(put.method, http::Method::PUT);
    assert_eq!(put.path, "/api/v1/namespaces/default/configmaps/app-cfg");
    let body: Value = serde_json::from_slice(&put.body).unwrap();
    assert_eq!(body["metadata"]["resourceVersion"], "17");
    assert_eq!(body["data"]["mode"], "prod");
    assert_eq!(app.journal.len(), 1);
    assert!(app.journal.lines()[1].contains("edit"));

    recv_msg_matching(&mut app, &mut rx, |app| {
        app.flash.contains("configmap app-cfg updated")
    })
    .await;
    assert!(!app.flash_err);
}

#[tokio::test]
async fn native_yaml_edit_detects_noop_reopens_parse_error_and_reports_409_conflict() {
    let (mut app, mut rx) = test_app();
    app.cluster
        .register_kind("", "ConfigMap", "configmaps", true);
    app.switch_kind("configmaps");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "cfg", "namespace": "default", "resourceVersion": "5"},
            "data": {"k": "v"}
        }),
    );
    app.table_state.select(Some(0));

    // 1. Exact no-op & comment-only semantic no-op both skip confirmation and clean up temp dir.
    let path = open_table_yaml_editor(&mut app);
    let original_text = std::fs::read_to_string(&path).unwrap();
    close_yaml_editor(
        &mut app,
        &path,
        &format!("# just a comment\n{original_text}"),
    );
    assert!(!path.exists());
    assert!(!path.parent().unwrap().exists());
    assert_eq!(app.mode, Mode::Table);
    assert_eq!(app.flash, "resource not changed");
    assert!(app.journal.is_empty());

    // 2. Parse error reopens editor with `# error:` header on 0o600 temp file;
    //    saving unchanged cancels cleanly and deletes temp dir.
    let path = open_table_yaml_editor(&mut app);
    close_yaml_editor(&mut app, &path, "apiVersion: [\n");
    assert!(app.flash_err);
    let retry_path = std::path::PathBuf::from(edit_argv(&mut app).last().unwrap());
    assert_eq!(retry_path, path);
    let retry_text = std::fs::read_to_string(&retry_path).unwrap();
    assert!(retry_text.starts_with("# error:"), "{retry_text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&retry_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    close_yaml_editor(&mut app, &retry_path, "");
    assert!(!retry_path.parent().unwrap().exists());
    assert_eq!(app.flash, "resource not changed");

    // 3. Editor failure drops temp dir without confirming.
    let path = open_table_yaml_editor(&mut app);
    std::fs::write(&path, "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cfg\n  namespace: default\n  resourceVersion: '5'\ndata:\n  k: new\n").unwrap();
    app.handle_command_result(None, Err(std::io::Error::other("exit 1")), None);
    app.after_suspend();
    assert!(!path.parent().unwrap().exists());
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("editor failed"), "{}", app.flash);
    // Dismiss the command-failure popup before starting the next edit.
    app.handle_key(press(KeyCode::Esc)).unwrap();

    // 4. 409 Conflict from API server surfaces cleanly.
    let mut reqs = mock_client(&mut app, |_, _, _| {
        (
            409,
            json!({
                "apiVersion": "v1",
                "kind": "Status",
                "status": "Failure",
                "message": "Operation cannot be fulfilled on configmaps \"cfg\": the object has been modified",
                "reason": "Conflict",
                "code": 409
            }),
        )
    });
    let path = open_table_yaml_editor(&mut app);
    let edited = touch_yaml_label(&path, "env", "prod");
    close_yaml_editor(&mut app, &path, &edited);
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), reqs.recv())
        .await
        .unwrap()
        .unwrap();
    recv_msg_matching(&mut app, &mut rx, |app| app.flash.contains("409 conflict")).await;
    assert!(app.flash_err);
}

#[cfg(unix)]
#[tokio::test]
async fn native_yaml_edit_refuses_symlink_swap_and_cleans_up() {
    use std::os::unix::fs::symlink;

    let (mut app, _rx) = app_with_pod();
    let path = open_table_yaml_editor(&mut app);
    let outside =
        std::env::temp_dir().join(format!("sofka-yaml-symlink-target-{}", std::process::id()));
    std::fs::write(
        &outside,
        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: a\n  namespace: default\n",
    )
    .unwrap();
    std::fs::remove_file(&path).unwrap();
    symlink(&outside, &path).unwrap();

    app.handle_command_result(None, Ok(()), None);
    app.after_suspend();
    assert!(!path.parent().unwrap().exists());
    assert!(app.flash_err);
    assert_eq!(app.mode, Mode::Table);
    assert!(app.confirm_action.is_none());
    let _ = std::fs::remove_file(outside);
}

#[tokio::test]
async fn native_yaml_edit_cancels_cleanly_on_context_switch_and_readonly() {
    let (mut app, _rx) = app_with_pod();

    // Read-only rejects `e` before spawning any task.
    app.readonly = true;
    app.handle_key(press(KeyCode::Char('e'))).unwrap();
    assert!(app.document_edit_task.is_none());
    assert!(app.flash.contains("read-only"));
    app.readonly = false;

    // Pending confirmation is cancelled when context_epoch advances.
    let path = open_table_yaml_editor(&mut app);
    let edited = touch_yaml_label(&path, "env", "prod");
    close_yaml_editor(&mut app, &path, &edited);
    assert_eq!(app.mode, Mode::Confirm);

    // Simulate context epoch change before user hits y.
    app.context_epoch = app.context_epoch.wrapping_add(1);
    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    assert!(app.flash.contains("context changed"), "{}", app.flash);
    assert!(app.journal.is_empty());

    // `cancel_pending_modals` removes an active temp dir when context switches.
    let path = open_table_yaml_editor(&mut app);
    assert!(path.exists());
    app.cancel_pending_modals();
    assert!(!path.exists());
    assert!(!path.parent().unwrap().exists());
}

// =========================================================================
// 2. Deployment rollout pause / resume
// =========================================================================

#[tokio::test]
async fn rollout_pause_and_resume_toggle_bulk_guardrails_managed_and_epoch() {
    let (mut app, mut rx) = test_app();
    app.switch_kind("deployments");
    apply(
        &mut app,
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "api",
                "namespace": "default",
                "labels": {
                    "kustomize.toolkit.fluxcd.io/name": "apps",
                    "kustomize.toolkit.fluxcd.io/namespace": "flux-system"
                }
            },
            "spec": {"replicas": 2}
        }),
    );
    apply(
        &mut app,
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"replicas": 2}
        }),
    );
    app.table_state.select(Some(0));

    // Read-only rejects P and :rollout-pause.
    app.readonly = true;
    app.handle_key(press(KeyCode::Char('P'))).unwrap();
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("read-only"));
    run_palette(&mut app, "rollout-pause");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("read-only"));
    app.readonly = false;

    // Guardrail deny & max_bulk block pause.
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["rollout-pause".into()],
        deny: true,
        reason: Some("managed by cd".into()),
        ..Default::default()
    }];
    app.handle_key(press(KeyCode::Char('P'))).unwrap();
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("blocked by guardrail"));
    assert!(app.flash.contains("managed by cd"));

    // Mark both rows and enforce max_bulk = 1.
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["rollout-pause".into()],
        max_bulk: Some(1),
        ..Default::default()
    }];
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Down)).unwrap();
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Char('P'))).unwrap();
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("exceeds the max of 1"), "{}", app.flash);

    // Allow bulk with plain confirm; verify Flux warning + Merge patch to both deployments.
    app.guardrails.clear();
    let mut reqs = mock_client(&mut app, |_, _, _| (200, json!({"status": "Success"})));
    app.handle_key(press(KeyCode::Char('P'))).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    assert!(
        app.confirm_label.contains("Flux Kustomization/apps"),
        "{}",
        app.confirm_label
    );
    assert!(
        app.confirm_label
            .contains("Pause rollout of 2 deployments?"),
        "{}",
        app.confirm_label
    );
    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    assert_eq!(app.mode, Mode::Table);
    assert!(app.marked.is_empty());
    assert_eq!(app.journal.len(), 1);
    assert!(app.journal.lines()[1].contains("rollout-pause"));

    let mut patched = Vec::new();
    for _ in 0..2 {
        let req = next_req(&mut reqs, http::Method::PATCH).await;
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body, json!({"spec": {"paused": true}}));
        patched.push(req.path);
    }
    patched.sort();
    assert_eq!(
        patched,
        [
            "/apis/apps/v1/namespaces/default/deployments/api",
            "/apis/apps/v1/namespaces/default/deployments/web"
        ]
    );
    recv_msg_matching(&mut app, &mut rx, |app| {
        app.flash.contains("paused rollout of 2 deployments")
    })
    .await;

    // Complete any watch reset buffered while draining messages, then mark "api"
    // as paused in the store and test :rollout-pause (already paused) and
    // :rollout-resume with typed guardrail confirmation.
    app.handle_msg(Msg::Synced {
        generation: app.generation,
    });
    apply(
        &mut app,
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "api", "namespace": "default"},
            "spec": {"replicas": 2, "paused": true}
        }),
    );
    app.table_state.select(Some(0));
    run_palette(&mut app, "rollout-pause");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("already paused"), "{}", app.flash);

    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["rollout-resume".into()],
        confirmation: Some("type-resource-name".into()),
        ..Default::default()
    }];
    // `P` toggles a paused deployment to resume.
    app.handle_key(press(KeyCode::Char('P'))).unwrap();
    assert_eq!(app.mode, Mode::Prompt);
    assert!(
        app.prompt_label
            .contains("Resume rollout of deployment api")
    );
    assert!(app.prompt_label.contains("type 'api' to confirm"));
    type_and_enter(&mut app, "api");
    let req = next_req(&mut reqs, http::Method::PATCH).await;
    assert_eq!(req.method, http::Method::PATCH);
    assert_eq!(req.path, "/apis/apps/v1/namespaces/default/deployments/api");
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body, json!({"spec": {"paused": false}}));
    assert_eq!(app.journal.len(), 2);
    assert!(app.journal.lines()[1].contains("rollout-resume"));

    // Context epoch change cancels a pending rollout confirmation.
    app.guardrails.clear();
    run_palette(&mut app, "rollout-resume");
    assert_eq!(app.mode, Mode::Confirm);
    app.context_epoch = app.context_epoch.wrapping_add(1);
    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    assert!(app.flash.contains("context changed"));
    assert_eq!(app.journal.len(), 2);
    drain_messages(&mut app, &mut rx);
}

#[tokio::test]
async fn rollout_pause_rejects_non_deployments() {
    let (mut app, _rx) = app_with_pod();
    run_palette(&mut app, "rollout-pause");
    assert_eq!(app.mode, Mode::Table);
    assert!(
        app.flash.contains("applies to deployments"),
        "{}",
        app.flash
    );
}

// =========================================================================
// 3. Node taint / untaint
// =========================================================================

#[tokio::test]
async fn node_taint_prompt_live_read_patch_conflict_guardrails_and_epoch() {
    let (mut app, mut rx) = test_app();
    app.switch_kind("nodes");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "worker-1", "resourceVersion": "10"},
            "spec": {
                "taints": [
                    {"key": "old", "value": "1", "effect": "NoSchedule"},
                    {"key": "keep", "effect": "PreferNoSchedule"}
                ]
            }
        }),
    );
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "worker-2", "resourceVersion": "20"},
            "spec": {"taints": []}
        }),
    );
    app.table_state.select(Some(0));

    // Read-only blocks :taint.
    app.readonly = true;
    run_palette(&mut app, "taint");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("read-only"));
    app.readonly = false;

    // Guardrail deny blocks before opening prompt.
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["taint".into()],
        deny: true,
        reason: Some("nodes are immutable".into()),
        ..Default::default()
    }];
    run_palette(&mut app, "taint");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("nodes are immutable"));
    app.guardrails.clear();

    // Interactive prompt validates syntax and keeps prompt open on error.
    run_palette(&mut app, "taint");
    assert_eq!(app.mode, Mode::Prompt);
    type_and_enter(&mut app, "gpu=true:InvalidEffect");
    assert_eq!(app.mode, Mode::Prompt, "invalid syntax keeps prompt open");
    assert!(app.flash_err && app.flash.contains("invalid taint effect"));

    // Clear and submit valid add + remove.
    app.handle_key(ctrl(KeyCode::Char('u'))).unwrap();
    type_and_enter(&mut app, "dedicated=gpu:NoSchedule old-");
    assert_eq!(app.mode, Mode::Confirm);
    assert!(app.confirm_label.contains("set dedicated=gpu:NoSchedule"));
    assert!(app.confirm_label.contains("remove old"));

    let live_node = json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": {"name": "worker-1", "resourceVersion": "11"},
        "spec": {
            "taints": [
                {"key": "old", "value": "1", "effect": "NoSchedule"},
                {"key": "keep", "effect": "PreferNoSchedule"}
            ]
        }
    });
    let mut reqs = mock_client(&mut app, move |method, _, _| match *method {
        http::Method::GET => (200, live_node.clone()),
        http::Method::PATCH => (200, json!({"status": "Success"})),
        _ => (500, json!({})),
    });

    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    let get = tokio::time::timeout(Duration::from_secs(2), reqs.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(get.method, http::Method::GET);
    assert_eq!(get.path, "/api/v1/nodes/worker-1");

    let patch = next_req(&mut reqs, http::Method::PATCH).await;
    assert_eq!(patch.path, "/api/v1/nodes/worker-1");
    assert_eq!(
        patch.content_type.as_deref(),
        Some("application/json-patch+json")
    );
    let body: Value = serde_json::from_slice(&patch.body).unwrap();
    assert_eq!(
        body,
        json!([
            {"op": "test", "path": "/metadata/resourceVersion", "value": "11"},
            {
                "op": "replace",
                "path": "/spec/taints",
                "value": [
                    {"key": "keep", "effect": "PreferNoSchedule"},
                    {"key": "dedicated", "value": "gpu", "effect": "NoSchedule"}
                ]
            }
        ])
    );
    assert_eq!(app.journal.len(), 1);
    assert!(app.journal.lines()[1].contains("taint"));
    recv_msg_matching(&mut app, &mut rx, |app| {
        app.flash.contains("tainted node worker-1")
    })
    .await;

    // Removing the last taint sends RFC 6902 `test` + `remove /spec/taints`.
    let mut reqs = mock_client(&mut app, |method, _, _| match *method {
        http::Method::GET => (
            200,
            json!({
                "apiVersion": "v1",
                "kind": "Node",
                "metadata": {"name": "worker-1", "resourceVersion": "11b"},
                "spec": {"taints": [{"key": "only", "effect": "NoSchedule"}]}
            }),
        ),
        http::Method::PATCH => (200, json!({"status": "Success"})),
        _ => (500, json!({})),
    });
    run_palette(&mut app, "taint only-");
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    let patch = next_req(&mut reqs, http::Method::PATCH).await;
    assert_eq!(
        patch.content_type.as_deref(),
        Some("application/json-patch+json")
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&patch.body).unwrap(),
        json!([
            {"op": "test", "path": "/metadata/resourceVersion", "value": "11b"},
            {"op": "remove", "path": "/spec/taints"}
        ])
    );
    recv_msg_matching(&mut app, &mut rx, |app| {
        app.flash.contains("tainted node worker-1")
    })
    .await;

    // Adding a taint to a node with no `spec.taints` sends `test` + `add /spec/taints`,
    // and both HTTP 422 (RFC 6902 test failure) and HTTP 409 report a clean conflict.
    for (status_code, reason, message) in [
        (
            422u16,
            "Invalid",
            "the server rejected our request due to an error in our request: test operation failed",
        ),
        (409u16, "Conflict", "conflict"),
    ] {
        let conflict_count = Arc::new(Mutex::new(0usize));
        let cc = conflict_count.clone();
        let mut reqs = mock_client(&mut app, move |method, _, _| match *method {
            http::Method::GET => (
                200,
                json!({
                    "apiVersion": "v1",
                    "kind": "Node",
                    "metadata": {"name": "worker-1", "resourceVersion": "12"},
                    "spec": {}
                }),
            ),
            http::Method::PATCH => {
                *cc.lock().unwrap() += 1;
                (
                    status_code,
                    json!({
                        "apiVersion": "v1",
                        "kind": "Status",
                        "status": "Failure",
                        "message": message,
                        "reason": reason,
                        "code": status_code
                    }),
                )
            }
            _ => (500, json!({})),
        });
        run_palette(&mut app, "taint gpu:NoExecute");
        assert_eq!(app.mode, Mode::Confirm);
        app.handle_key(press(KeyCode::Char('y'))).unwrap();
        let patch = next_req(&mut reqs, http::Method::PATCH).await;
        assert_eq!(
            patch.content_type.as_deref(),
            Some("application/json-patch+json")
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&patch.body).unwrap(),
            json!([
                {"op": "test", "path": "/metadata/resourceVersion", "value": "12"},
                {
                    "op": "add",
                    "path": "/spec/taints",
                    "value": [{"key": "gpu", "effect": "NoExecute"}]
                }
            ])
        );
        let code_str = format!("conflict ({status_code})");
        recv_msg_matching(&mut app, &mut rx, |app| {
            app.flash.contains(&code_str) && app.flash.contains("retry")
        })
        .await;
        assert!(app.flash_err);
        assert_eq!(*conflict_count.lock().unwrap(), 1);
    }

    // Missing metadata.resourceVersion fails closed without sending a PATCH.
    let patch_sent = Arc::new(Mutex::new(false));
    let ps = patch_sent.clone();
    let _reqs = mock_client(&mut app, move |method, _, _| match *method {
        http::Method::GET => (
            200,
            json!({
                "apiVersion": "v1",
                "kind": "Node",
                "metadata": {"name": "worker-1"},
                "spec": {}
            }),
        ),
        http::Method::PATCH => {
            *ps.lock().unwrap() = true;
            (200, json!({"status": "Success"}))
        }
        _ => (500, json!({})),
    });
    run_palette(&mut app, "taint gpu:NoSchedule");
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    recv_msg_matching(&mut app, &mut rx, |app| {
        app.flash.contains("missing metadata.resourceVersion")
    })
    .await;
    assert!(app.flash_err);
    assert!(!*patch_sent.lock().unwrap());

    // Context switch invalidates an open taint prompt.
    run_palette(&mut app, "taint");
    assert_eq!(app.mode, Mode::Prompt);
    app.context_epoch = app.context_epoch.wrapping_add(1);
    type_and_enter(&mut app, "gpu:NoSchedule");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("context changed"), "{}", app.flash);
}

#[tokio::test]
async fn node_taint_respects_custom_keybinding_and_rejects_non_nodes() {
    let (mut app, _rx) = test_app();
    app.switch_kind("nodes");
    apply(
        &mut app,
        json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n1"}}),
    );
    app.table_state.select(Some(0));

    let cfg: crate::config::Config = toml::from_str("[keys.table]\ntaint = \"K\"\n").unwrap();
    app.keymap = crate::keymap::Keymap::compile(&cfg.keys).unwrap();
    app.handle_key(press(KeyCode::Char('K'))).unwrap();
    assert_eq!(app.mode, Mode::Prompt);
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);

    // On pods, `:taint` warns cleanly.
    app.switch_kind("pods");
    apply(
        &mut app,
        json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p1", "namespace": "default"}}),
    );
    app.table_state.select(Some(0));
    run_palette(&mut app, "taint");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("taint applies to nodes"));
}

// =========================================================================
// 4. Bulk label / annotate
// =========================================================================

#[tokio::test]
async fn bulk_label_and_annotate_merge_patch_guardrails_managed_and_epoch() {
    let (mut app, mut rx) = test_app();
    app.switch_kind("pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "p1",
                "namespace": "default",
                "annotations": {
                    "argocd.argoproj.io/tracking-id": "shop:v1/Pod:default/p1"
                }
            }
        }),
    );
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "p2", "namespace": "default"}
        }),
    );
    app.table_state.select(Some(0));

    // Read-only rejects both.
    app.readonly = true;
    run_palette(&mut app, "label env=prod");
    assert!(app.flash.contains("read-only"));
    run_palette(&mut app, "annotate owner=core");
    assert!(app.flash.contains("read-only"));
    app.readonly = false;

    // Mark both pods.
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Down)).unwrap();
    app.handle_key(press(KeyCode::Char(' '))).unwrap();

    // Guardrail max_bulk blocks bulk label when exceeded.
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["label".into()],
        max_bulk: Some(1),
        ..Default::default()
    }];
    run_palette(&mut app, "label");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("exceeds the max of 1"));

    // Guardrail type-resource-name requires target count ("2") for bulk label.
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["label".into()],
        confirmation: Some("type-resource-name".into()),
        ..Default::default()
    }];
    run_palette(&mut app, "label");
    assert_eq!(app.mode, Mode::Prompt);
    // Invalid label key keeps prompt open.
    type_and_enter(&mut app, "bad/key/extra=1");
    assert_eq!(app.mode, Mode::Prompt);
    assert!(app.flash_err && app.flash.contains("invalid label key"));

    app.handle_key(ctrl(KeyCode::Char('u'))).unwrap();
    type_and_enter(&mut app, "env=prod old-");
    assert_eq!(app.mode, Mode::Prompt);
    assert!(app.prompt_label.contains("Label 2 pods"));
    assert!(
        app.prompt_label
            .contains("Managed by Argo CD Application shop")
            || app.prompt_label.contains("1/2 managed")
    );
    assert!(app.prompt_label.contains("type '2' to confirm"));

    let mut reqs = mock_client(&mut app, |_, _, _| (200, json!({"status": "Success"})));
    type_and_enter(&mut app, "2");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.marked.is_empty());
    assert_eq!(app.journal.len(), 1);
    assert!(app.journal.lines()[1].contains("label"));

    let mut paths = Vec::new();
    for _ in 0..2 {
        let req = next_req(&mut reqs, http::Method::PATCH).await;
        assert_eq!(
            req.content_type.as_deref(),
            Some("application/merge-patch+json")
        );
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(
            body,
            json!({"metadata": {"labels": {"env": "prod", "old": null}}})
        );
        paths.push(req.path);
    }
    paths.sort();
    assert_eq!(
        paths,
        [
            "/api/v1/namespaces/default/pods/p1",
            "/api/v1/namespaces/default/pods/p2"
        ]
    );
    recv_msg_matching(&mut app, &mut rx, |app| {
        app.flash.contains("labeled 2 pods")
    })
    .await;

    // Inline `:annotate` with quoted value containing spaces and key removal.
    app.guardrails.clear();
    app.table_state.select(Some(0));
    run_palette(
        &mut app,
        r#"annotate example.com/note="hello world" legacy-"#,
    );
    assert_eq!(app.mode, Mode::Confirm);
    assert!(app.confirm_label.contains("Annotate pod p1 in default"));
    assert!(
        app.confirm_label
            .contains("Managed by Argo CD Application shop")
    );
    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    let req = next_req(&mut reqs, http::Method::PATCH).await;
    assert_eq!(req.method, http::Method::PATCH);
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(
        body,
        json!({"metadata": {"annotations": {"example.com/note": "hello world", "legacy": null}}})
    );
    assert_eq!(app.journal.len(), 2);
    assert!(app.journal.lines()[1].contains("annotate"));

    // Context switch cancels pending annotate prompt.
    let cfg: crate::config::Config = toml::from_str("[keys.table]\nannotate = \"M\"\n").unwrap();
    app.keymap = crate::keymap::Keymap::compile(&cfg.keys).unwrap();
    app.handle_key(press(KeyCode::Char('M'))).unwrap();
    assert_eq!(app.mode, Mode::Prompt);
    app.context_epoch = app.context_epoch.wrapping_add(1);
    type_and_enter(&mut app, "team=core");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("context changed"), "{}", app.flash);
    drain_messages(&mut app, &mut rx);
}
