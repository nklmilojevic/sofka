use super::*;
use crate::app::Pane;
use crate::app::dir::{
    DirEntryKind, MAX_MANIFEST_VIEW_BYTES, path_has_comma_for_f, preview_lines, read_manifest_file,
    run_kubectl_with_timeout,
};
use crate::app::drain::is_daemonset_pod;
use crate::app::helpers::{
    argocd_appset_suspend_patch, argocd_suspend_patch, argocd_sync_patch, drainable_pod,
};
use crate::argocd::Destination;
use crate::pvcexplore::{EntryKind, Mount};
use http_body_util::BodyExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(prefix: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sofka-{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(std::fs::canonicalize(&dir).unwrap_or(dir))
    }
}

impl std::ops::Deref for ScratchDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_palette(app: &mut App, cmd: &str) {
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    for c in cmd.chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();
}

fn json_response(code: u16, body: Value) -> http::Response<kube::client::Body> {
    let bytes = serde_json::to_vec(&body).unwrap();
    http::Response::builder()
        .status(code)
        .header("content-type", "application/json")
        .body(kube::client::Body::from(bytes))
        .unwrap()
}

fn kube_status(code: u16, reason: &str, message: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Status",
        "status": if code < 300 { "Success" } else { "Failure" },
        "code": code,
        "reason": reason,
        "message": message,
    })
}

fn recording_client(
    handler: impl Fn(String, String, String, Value) -> (u16, Value) + Send + Sync + 'static,
) -> kube::Client {
    let handler = Arc::new(handler);
    kube::Client::new(
        tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let handler = Arc::clone(&handler);
            async move {
                let method = request.method().to_string();
                let path = request.uri().path().to_string();
                let query = request.uri().query().unwrap_or("").to_string();
                let body = request.into_body().collect().await.unwrap().to_bytes();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (code, resp) = handler(method, path, query, body);
                Ok::<_, std::convert::Infallible>(json_response(code, resp))
            }
        }),
        "default",
    )
}

async fn drain_until_msg(
    app: &mut App,
    rx: &mut Receiver<Msg>,
    mut stop: impl FnMut(&App) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(12), async {
        while !stop(app) {
            let msg = rx.recv().await.expect("channel closed before condition");
            app.handle_msg(msg);
        }
    })
    .await
    .expect("timed out waiting for app state");
}

// ---------------------------------------------------------------------------
// 1. Context rename updates cli_context for kubectl / helm shell-outs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn context_rename_updates_cli_context_for_kubectl_and_helm() {
    let (mut app, _rx) = test_app();
    assert_eq!(app.cluster.kubectl_context(), Some("test"));

    let claim = app.claim_status("renaming…");
    app.handle_msg(Msg::ContextRenamed {
        generation: app.generation,
        claim,
        old: "test".into(),
        new: "prod-eu".into(),
        result: Ok(()),
    });

    assert_eq!(app.cluster.context, "prod-eu");
    assert_eq!(app.cluster.kubectl_context(), Some("prod-eu"));
    assert_eq!(app.kubectl_base(), ["kubectl", "--context", "prod-eu"]);
    assert_eq!(app.helm_base(), ["helm", "--kube-context", "prod-eu"]);

    // Renaming a non-active context leaves the active cli_context intact.
    let claim = app.claim_status("renaming…");
    app.handle_msg(Msg::ContextRenamed {
        generation: app.generation,
        claim,
        old: "staging".into(),
        new: "staging-2".into(),
        result: Ok(()),
    });
    assert_eq!(app.cluster.kubectl_context(), Some("prod-eu"));
}

// ---------------------------------------------------------------------------
// 2. Container picker `d` targets captured container_pod, not live selection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn container_picker_debug_targets_captured_pod_after_selection_moves() {
    let (mut app, _rx) = test_app();
    app.switch_kind("pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "pod-a", "namespace": "default"},
            "spec": {"containers": [{"name": "api"}, {"name": "sidecar"}]}
        }),
    );
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "pod-b", "namespace": "default"},
            "spec": {"containers": [{"name": "worker"}]}
        }),
    );
    app.table_state.select(Some(0));

    // Open container picker on pod-a.
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.mode, Mode::Containers);
    assert_eq!(
        app.container_pod,
        Some(("default".to_string(), "pod-a".to_string()))
    );

    // Move underlying table cursor to pod-b while picker is open.
    app.table_state.select(Some(1));
    assert_eq!(
        app.selected_ref().and_then(|o| o.metadata.name.as_deref()),
        Some("pod-b")
    );

    // Pick `sidecar` and press `d` (Action::Debug).
    app.handle_key(press(KeyCode::Char('j'))).unwrap();
    app.handle_key(press(KeyCode::Char('d'))).unwrap();
    assert_eq!(app.mode, Mode::Prompt);
    assert!(
        matches!(
            &app.prompt_kind,
            Some(PromptKind::Debug {
                ns,
                pod,
                target: Some(target),
                ..
            }) if ns == "default" && pod == "pod-a" && target == "sidecar"
        ),
        "expected debug prompt targeting pod-a/sidecar"
    );
}

// ---------------------------------------------------------------------------
// 3. :dir manifest browser & kubectl runner
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn dir_run_kubectl_handles_large_payload_without_deadlock_and_enforces_timeout() {
    let payload = "x".repeat(256 * 1024);
    let argv: Vec<std::ffi::OsString> = ["sh", "-c", "cat"].map(Into::into).to_vec();
    let out = run_kubectl_with_timeout(argv, Some(&payload), Duration::from_secs(5))
        .await
        .expect("256 KiB stdin/stdout must not deadlock");
    assert_eq!(out.code, Some(0));
    assert_eq!(out.stdout.len(), payload.len());

    let hang: Vec<std::ffi::OsString> = ["sh", "-c", "sleep 10"].map(Into::into).to_vec();
    let err = match run_kubectl_with_timeout(hang, None, Duration::from_millis(150)).await {
        Ok(_) => panic!("hanging subprocess should time out"),
        Err(err) => err,
    };
    assert!(err.contains("timed out"), "{err}");
}

#[test]
fn dir_preview_lines_preserves_hunk_content_starting_with_dashes_or_pluses() {
    let diff = "\
diff -u -N /tmp/LIVE-1/v1.ConfigMap.default.web /tmp/MERGED-2/v1.ConfigMap.default.web
--- /tmp/LIVE-1/v1.ConfigMap.default.web\t2026-10-16
+++ /tmp/MERGED-2/v1.ConfigMap.default.web\t2026-10-16
@@ -1,4 +1,4 @@
--- old-doc-separator
+++ new-doc-separator
--- --old-comment
+++ ++new-flag
";
    assert_eq!(
        preview_lines(diff),
        [
            "── v1.ConfigMap.default.web",
            "@@ -1,4 +1,4 @@",
            "--- old-doc-separator",
            "+++ new-doc-separator",
            "--- --old-comment",
            "+++ ++new-flag",
        ]
    );
}

#[tokio::test]
async fn dir_active_namespace_comma_path_and_file_size_guardrails() {
    let dir = ScratchDir::new("dir-ops");
    std::fs::write(dir.join("a,b.yaml"), "kind: ConfigMap\n").unwrap();
    std::fs::write(dir.join("ok.yaml"), "kind: ConfigMap\n").unwrap();
    std::fs::create_dir_all(dir.join("k,1")).unwrap();
    std::fs::write(dir.join("k,1/kustomization.yaml"), "resources: []\n").unwrap();

    // Comma check refuses -f manifests/dirs, allows -k kustomizations.
    assert!(path_has_comma_for_f(
        &dir.join("a,b.yaml"),
        DirEntryKind::Manifest
    ));
    assert!(!path_has_comma_for_f(
        &dir.join("k,1"),
        DirEntryKind::Kustomization
    ));

    // Active namespace pinning and pattern rejection.
    let (mut app, _rx) = test_app();
    app.namespace = "staging".into();
    assert_eq!(
        app.dir_kubectl_base().unwrap(),
        vec![
            std::ffi::OsString::from("kubectl"),
            "--context".into(),
            "test".into(),
            "-n".into(),
            "staging".into()
        ]
    );
    app.namespace = String::new();
    assert_eq!(
        app.dir_kubectl_base().unwrap(),
        vec![
            std::ffi::OsString::from("kubectl"),
            "--context".into(),
            "test".into()
        ]
    );

    // Open :dir via handle_key and verify comma path is rejected on `a` and `d`.
    app.namespace = "staging".into();
    run_palette(&mut app, &format!("dir {}", dir.display()));
    assert_eq!(app.mode, Mode::Dir);
    let comma_idx = app
        .dir
        .entries
        .iter()
        .position(|e| e.name == "a,b.yaml")
        .unwrap();
    app.dir.state.select(Some(comma_idx));
    app.handle_key(press(KeyCode::Char('a'))).unwrap();
    assert!(app.flash.contains(','), "{}", app.flash);
    assert!(app.flash_err);

    // Namespace pattern rejected cleanly via handle_key on a valid manifest.
    app.namespace = "prod-*".into();
    let ok_idx = app
        .dir
        .entries
        .iter()
        .position(|e| e.name == "ok.yaml")
        .unwrap();
    app.dir.state.select(Some(ok_idx));
    app.handle_key(press(KeyCode::Char('a'))).unwrap();
    assert!(app.flash.contains("select one namespace"), "{}", app.flash);
    assert!(app.flash_err);

    // File size cap rejects oversized files; small files succeed.
    let big = dir.join("big.yaml");
    std::fs::write(&big, "a".repeat(256)).unwrap();
    let err = read_manifest_file(&big, 128).unwrap_err();
    assert!(err.contains("too large"), "{err}");
    assert_eq!(
        read_manifest_file(&big, MAX_MANIFEST_VIEW_BYTES)
            .unwrap()
            .len(),
        1
    );

    // Moving cursor while async DirFile is in flight drops the stale response.
    app.namespace = "staging".into();
    let req_before = app.dir.request;
    app.handle_key(press(KeyCode::Enter)).unwrap();
    let req_started = app.dir.request;
    assert_eq!(req_started, req_before + 1);
    let claim = current_claim(&app);
    app.handle_key(press(KeyCode::Char('k'))).unwrap();
    app.handle_msg(Msg::DirFile {
        generation: app.generation,
        claim,
        request: req_started,
        title: "ok.yaml".into(),
        result: Ok(vec!["kind: ConfigMap".into()]),
    });
    assert_eq!(app.mode, Mode::Dir);
}

#[cfg(unix)]
#[test]
fn dir_read_manifest_file_rejects_fifo_without_blocking() {
    let dir = ScratchDir::new("dir-fifo");
    let fifo = dir.join("pipe.yaml");
    let c_path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    let err = read_manifest_file(&fifo, MAX_MANIFEST_VIEW_BYTES).unwrap_err();
    assert!(err.contains("not a regular file"), "{err}");
}

// ---------------------------------------------------------------------------
// 4. PVC Explorer & file transfer
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pvc_helper_applies_access_modes_and_node_affinity_outside_recovery() {
    // Case A: ReadOnlyMany claim gets readOnly: true even outside recovery mode.
    // Case B: ReadWriteOnce claim with consumer on node-7 gets nodeAffinity.
    // Case C: ReadWriteOncePod claim with consumer refuses helper creation.
    for (mode, consumer_node, expect_ro, expect_node, expect_err) in [
        ("ReadOnlyMany", None, true, None, false),
        (
            "ReadWriteOnce",
            Some("node-7"),
            false,
            Some("node-7"),
            false,
        ),
        ("ReadWriteOncePod", Some("node-7"), false, None, true),
    ] {
        let created = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let created_log = Arc::clone(&created);
        let consumer = consumer_node.map(|n| {
            json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "consumer-0", "namespace": "default"},
                "spec": {
                    "nodeName": n,
                    "volumes": [{"name": "v", "persistentVolumeClaim": {"claimName": "data"}}]
                },
                "status": {"phase": "Running"}
            })
        });
        let pvc = json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {"name": "data", "namespace": "default"},
            "spec": {"accessModes": [mode]}
        });
        let (mut app, mut rx) = app_with_pvc("Bound");
        app.cluster.client = recording_client(move |method, path, _query, body| {
            match (method.as_str(), path.as_str()) {
                ("GET", "/api/v1/namespaces/default/pods") => (
                    200,
                    json!({
                        "apiVersion": "v1",
                        "kind": "PodList",
                        "metadata": {},
                        "items": consumer.iter().cloned().collect::<Vec<_>>()
                    }),
                ),
                ("GET", "/api/v1/namespaces/default/persistentvolumeclaims/data") => {
                    (200, pvc.clone())
                }
                ("POST", "/api/v1/namespaces/default/pods") => {
                    created_log.lock().unwrap().push(body.clone());
                    let mut pod = body;
                    pod["metadata"]["name"] = json!("sofka-pvc-test");
                    (201, pod)
                }
                ("GET", "/api/v1/namespaces/default/pods/sofka-pvc-test") => (
                    200,
                    json!({
                        "apiVersion": "v1",
                        "kind": "Pod",
                        "metadata": {"name": "sofka-pvc-test", "namespace": "default"},
                        "status": {"phase": "Running"}
                    }),
                ),
                ("DELETE", "/api/v1/namespaces/default/pods/sofka-pvc-test") => {
                    (200, kube_status(200, "OK", "deleted"))
                }
                other => panic!("unexpected pvc helper request: {other:?}"),
            }
        });

        app.handle_key(press(KeyCode::Char('x'))).unwrap();
        // Resolve finds no running pod -> prompts to create helper (non-recovery).
        resolve_pvc(&mut app, Ok(None));
        assert_eq!(app.mode, Mode::Confirm);
        app.handle_key(press(KeyCode::Enter)).unwrap();

        drain_until_msg(&mut app, &mut rx, |app| {
            if expect_err {
                app.flash_err
            } else {
                app.mode == Mode::PvcExplore
            }
        })
        .await;

        let pods = created.lock().unwrap();
        if expect_err {
            assert!(
                pods.is_empty(),
                "RWOP must be refused before creating helper pod"
            );
            assert!(app.flash.contains("ReadWriteOncePod"), "{}", app.flash);
        } else {
            assert_eq!(pods.len(), 1, "mode={mode}");
            let ro = pods[0]
                .pointer("/spec/containers/0/volumeMounts/0/readOnly")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            assert_eq!(ro, expect_ro, "mode={mode}");
            let pinned_node = pods[0]
                .pointer("/spec/affinity/nodeAffinity/requiredDuringSchedulingIgnoredDuringExecution/nodeSelectorTerms/0/matchFields/0/values/0")
                .and_then(Value::as_str);
            assert_eq!(pinned_node, expect_node, "mode={mode}");
        }
    }
}

#[tokio::test]
async fn pvc_helper_startup_retries_transient_get_and_deletes_in_originating_cluster() {
    let gets = Arc::new(AtomicUsize::new(0));
    let gets_clone = Arc::clone(&gets);
    let deletes_a = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes_a_clone = Arc::clone(&deletes_a);
    let deletes_b = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes_b_clone = Arc::clone(&deletes_b);

    let client_a = recording_client(move |method, path, _query, body| {
        match (method.as_str(), path.as_str()) {
            ("GET", "/api/v1/namespaces/default/pods") => (
                200,
                json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": []}),
            ),
            ("GET", "/api/v1/namespaces/default/persistentvolumeclaims/data") => (
                200,
                json!({
                    "apiVersion": "v1",
                    "kind": "PersistentVolumeClaim",
                    "metadata": {"name": "data", "namespace": "default"},
                    "spec": {"accessModes": ["ReadWriteMany"]}
                }),
            ),
            ("POST", "/api/v1/namespaces/default/pods") => {
                let mut pod = body;
                pod["metadata"]["name"] = json!("sofka-pvc-origin");
                (201, pod)
            }
            ("GET", "/api/v1/namespaces/default/pods/sofka-pvc-origin") => {
                if gets_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                    (503, kube_status(503, "ServiceUnavailable", "transient"))
                } else {
                    (
                        200,
                        json!({
                            "apiVersion": "v1",
                            "kind": "Pod",
                            "metadata": {"name": "sofka-pvc-origin", "namespace": "default"},
                            "status": {"phase": "Running"}
                        }),
                    )
                }
            }
            ("DELETE", "/api/v1/namespaces/default/pods/sofka-pvc-origin") => {
                deletes_a_clone.lock().unwrap().push(path);
                (200, kube_status(200, "OK", "deleted"))
            }
            other => panic!("unexpected cluster A request: {other:?}"),
        }
    });

    let client_b = recording_client(move |method, path, _query, _body| {
        if method == "DELETE" {
            deletes_b_clone.lock().unwrap().push(path);
        }
        (200, kube_status(200, "OK", "ok"))
    });

    let (mut app, mut rx) = app_with_pvc("Bound");
    app.cluster.context = "cluster-a".into();
    app.cluster.client = client_a;

    app.handle_key(press(KeyCode::Char('x'))).unwrap();
    resolve_pvc(&mut app, Ok(None));
    app.handle_key(press(KeyCode::Enter)).unwrap();

    // First GET returns 503; retry succeeds on second GET -> opens PvcExplore.
    drain_until_msg(&mut app, &mut rx, |app| app.mode == Mode::PvcExplore).await;
    assert!(gets.load(Ordering::SeqCst) >= 2);

    // Switch cluster client/context before shutting down -> must delete on cluster A!
    app.cluster.context = "cluster-b".into();
    app.cluster.client = client_b;
    app.shutdown_pvc_helper().await;

    assert_eq!(
        deletes_a.lock().unwrap().as_slice(),
        ["/api/v1/namespaces/default/pods/sofka-pvc-origin"]
    );
    assert!(
        deletes_b.lock().unwrap().is_empty(),
        "helper pod must never be deleted against the new cluster"
    );

    // A late stale Msg::PvcTarget for the already-deleted helper must not flash a false warning.
    app.flash.clear();
    app.flash_err = false;
    app.discard_pvc_target(
        "default".into(),
        "cluster-a".into(),
        Ok(Some(Mount {
            pod: "sofka-pvc-origin".into(),
            container: "explore".into(),
            path: "/pvc".into(),
            sub_path: Some(String::new()),
            read_only: false,
            helper: true,
        })),
    );
    assert!(
        app.flash.is_empty(),
        "unexpected false flash: {}",
        app.flash
    );
}

#[tokio::test]
async fn pvc_helper_refcount_defers_deletion_until_active_transfer_finishes() {
    let deletes = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes_log = Arc::clone(&deletes);
    let (mut app, _rx) = app_with_pvc("Bound");
    app.cluster.client = recording_client(move |method, path, _query, _body| {
        if method == "DELETE" {
            deletes_log.lock().unwrap().push(path);
        }
        (200, kube_status(200, "OK", "deleted"))
    });

    app.handle_key(press(KeyCode::Char('x'))).unwrap();
    resolve_pvc(
        &mut app,
        Ok(Some(Mount {
            pod: "sofka-pvc-busy".into(),
            container: "explore".into(),
            path: "/pvc".into(),
            sub_path: Some(String::new()),
            read_only: false,
            helper: true,
        })),
    );
    list_pvc(
        &mut app,
        "/pvc",
        vec![pvc_entry("dump.tar", EntryKind::File, 1024)],
    );
    app.pvc.local_path = PathBuf::from(format!(
        "/sofka-nonexistent-pvc-refcount-{}",
        std::process::id()
    ));

    // Start download via `c` while helper pod is mounted.
    app.handle_key(press(KeyCode::Char('c'))).unwrap();
    let claim = current_claim(&app);

    // Close PVC explore via Esc while the transfer is still running.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);
    tokio::task::yield_now().await;
    assert!(
        deletes.lock().unwrap().is_empty(),
        "helper pod must not be deleted while transfer is still in flight"
    );

    // Once the transfer completes, the deferred delete fires.
    app.handle_msg(Msg::TransferDone {
        generation: app.generation,
        claim,
        result: Ok("copied".into()),
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while deletes.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("helper pod should be deleted after transfer completes");
    assert_eq!(
        deletes.lock().unwrap().as_slice(),
        ["/api/v1/namespaces/default/pods/sofka-pvc-busy"]
    );

    // A late same-context stale target for the already-deleted helper must not
    // send a duplicate DELETE or append a duplicate journal entry.
    let journal_before = app.journal.len();
    app.discard_pvc_target(
        "default".into(),
        app.cluster.context.clone(),
        Ok(Some(Mount {
            pod: "sofka-pvc-busy".into(),
            container: "explore".into(),
            path: "/pvc".into(),
            sub_path: Some(String::new()),
            read_only: false,
            helper: true,
        })),
    );
    tokio::task::yield_now().await;
    assert_eq!(deletes.lock().unwrap().len(), 1);
    assert_eq!(app.journal.len(), journal_before);
}

#[tokio::test]
async fn pvc_explorer_refuses_remote_symlinks_and_confirms_remote_overwrite() {
    let (mut app, _rx) = app_with_pvc("Bound");
    app.handle_key(press(KeyCode::Char('x'))).unwrap();
    resolve_pvc(&mut app, Ok(Some(pvc_mount())));
    // Colon-free virtual local path so Windows drive letters don't trip
    // `kubectl cp`'s `:` check before the symlink/overwrite checks run.
    app.pvc.local_path = PathBuf::from("/local");
    list_pvc(
        &mut app,
        "/srv",
        vec![
            pvc_entry("config.yaml", EntryKind::File, 10),
            pvc_entry("link", EntryKind::Link, 0),
        ],
    );

    // Remote pane: attempting to download symlink is refused.
    app.pvc.remote_state.select(Some(1));
    app.handle_key(press(KeyCode::Char('c'))).unwrap();
    assert!(app.flash.contains("symlink"), "{}", app.flash);
    assert!(app.transfers.is_empty());

    // Switch to Local pane and seed local entries directly.
    app.handle_key(press(KeyCode::Tab)).unwrap();
    app.pvc.local = vec![
        pvc_entry("config.yaml", EntryKind::File, 7),
        pvc_entry("fresh.yaml", EntryKind::File, 9),
        pvc_entry("link", EntryKind::File, 8),
    ];

    // Local `link` uploading over remote symlink `link` is refused.
    let link_idx = app.pvc.local.iter().position(|e| e.name == "link").unwrap();
    app.pvc.local_state.select(Some(link_idx));
    app.handle_key(press(KeyCode::Char('c'))).unwrap();
    assert!(app.flash.contains("remote symlink"), "{}", app.flash);
    assert_eq!(app.mode, Mode::PvcExplore);

    // Local `config.yaml` uploading over existing remote regular file prompts overwrite confirm.
    let cfg_idx = app
        .pvc
        .local
        .iter()
        .position(|e| e.name == "config.yaml")
        .unwrap();
    app.pvc.local_state.select(Some(cfg_idx));
    app.handle_key(press(KeyCode::Char('c'))).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    assert!(
        app.confirm_label.contains("Overwrite"),
        "{}",
        app.confirm_label
    );
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::PvcExplore);
    assert!(app.transfers.is_empty());

    // Local `fresh.yaml` has no remote collision and starts transfer directly.
    let fresh_idx = app
        .pvc
        .local
        .iter()
        .position(|e| e.name == "fresh.yaml")
        .unwrap();
    app.pvc.local_state.select(Some(fresh_idx));
    app.handle_key(press(KeyCode::Char('c'))).unwrap();
    assert_eq!(app.mode, Mode::PvcExplore);
    assert_eq!(app.transfers.len(), 1);
}

#[tokio::test]
async fn transfer_cp_argv_inserts_double_dash_rejects_colons_and_matches_root_anchor() {
    let (mut app, _rx) = app_with_pod();

    let argv = app
        .cp_argv(
            "default",
            "web",
            Some("app"),
            true,
            "-leading.txt",
            "/tmp/-out",
        )
        .unwrap();
    let dd = argv.iter().position(|a| a == "--").expect("missing --");
    assert_eq!(&argv[dd + 1..], ["-leading.txt", "web:/tmp/-out"]);

    for (ns, pod, src, dest) in [
        ("bad:ns", "web", "/a", "/b"),
        ("default", "bad:pod", "/a", "/b"),
        ("default", "web", "/a:b", "/c"),
        ("default", "web", "/a", "/c:d"),
    ] {
        assert!(
            app.cp_argv(ns, pod, None, true, src, dest).is_err(),
            "colon must be rejected for ({ns}, {pod}, {src}, {dest})"
        );
    }

    // Drive `t` (transfer menu -> Download -> prompt) through handle_key with a colon path -> flashes error.
    app.handle_key(press(KeyCode::Char('t'))).unwrap();
    assert_eq!(app.mode, Mode::TransferMenu);
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.mode, Mode::Prompt);
    type_prompt(&mut app, "/tmp/bad:file");
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.mode, Mode::Prompt);
    type_prompt(&mut app, "/tmp/out");
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert!(app.flash_err);
    assert!(app.flash.contains(':'), "{}", app.flash);

    // Local root `/` progress bar anchor stays `"/"` rather than trimming to `""`.
    let (mut pvc_app, _rx) = app_with_pvc("Bound");
    pvc_app.handle_key(press(KeyCode::Char('x'))).unwrap();
    resolve_pvc(&mut pvc_app, Ok(Some(pvc_mount())));
    pvc_app.pvc.local_path = PathBuf::from("/");
    let job = pvc_app
        .begin_transfer(
            "default".into(),
            "api-0".into(),
            Some("app".into()),
            true,
            "/etc-file.conf".into(),
            "/srv/etc-file.conf".into(),
        )
        .unwrap();
    pvc_app.handle_msg(Msg::TransferProgress {
        generation: pvc_app.generation,
        claim: job.claim,
        done: 50,
        total: Some(100),
    });
    assert_eq!(
        pvc_app.pane_transfers(Pane::Local, "/"),
        vec![("etc-file.conf", 50, 100)]
    );
}

// ---------------------------------------------------------------------------
// 5. Argo CD actions & destination matching
// ---------------------------------------------------------------------------

#[test]
fn argocd_appset_double_suspend_preserves_stash_and_automated_null_is_ignored() {
    use base64::Engine;

    // ApplicationSet double suspend must not clobber the original stashed policy.
    let mut appset = obj(json!({
        "apiVersion": "argoproj.io/v1alpha1",
        "kind": "ApplicationSet",
        "metadata": {
            "name": "fleet",
            "namespace": "argocd",
            "resourceVersion": "11"
        },
        "spec": {"syncPolicy": {"applicationsSync": "create-update"}}
    }));
    let first = argocd_appset_suspend_patch(&appset, true);
    assert_eq!(first["metadata"]["resourceVersion"], json!("11"));
    let stash = first["metadata"]["annotations"]["sofka.io/argocd-applications-sync"]
        .as_str()
        .unwrap()
        .to_string();

    // Apply first suspend and suspend again.
    appset
        .metadata
        .annotations
        .get_or_insert_default()
        .insert("sofka.io/argocd-applications-sync".into(), stash.clone());
    appset.data["spec"]["syncPolicy"]["applicationsSync"] = json!("create-only");
    let second = argocd_appset_suspend_patch(&appset, true);
    assert!(
        second
            .pointer("/metadata/annotations/sofka.io~1argocd-applications-sync")
            .is_none(),
        "second suspend must preserve original stash: {second}"
    );
    let resumed = argocd_appset_suspend_patch(&appset, false);
    assert_eq!(
        resumed["spec"]["syncPolicy"]["applicationsSync"],
        json!("create-update")
    );

    // Application with `automated: null` must not stash `null`, and must pin resourceVersion.
    let mut app_obj = obj(json!({
        "apiVersion": "argoproj.io/v1alpha1",
        "kind": "Application",
        "metadata": {
            "name": "guestbook",
            "namespace": "argocd",
            "resourceVersion": "42"
        },
        "spec": {"syncPolicy": {"automated": null}}
    }));
    let patch = argocd_suspend_patch(&app_obj, true);
    assert_eq!(patch["metadata"]["resourceVersion"], json!("42"));
    assert!(
        patch.pointer("/metadata/annotations").is_none(),
        "automated: null must not be stashed: {patch}"
    );

    // Even if a legacy null stash exists, resume falls back to `{}` rather than `null`.
    app_obj.metadata.annotations = Some(
        [(
            "sofka.io/argocd-automated".to_string(),
            base64::engine::general_purpose::STANDARD.encode(b"null"),
        )]
        .into_iter()
        .collect(),
    );
    let resume = argocd_suspend_patch(&app_obj, false);
    assert_eq!(resume["spec"]["syncPolicy"]["automated"], json!({}));

    // Active-operation sync refusal & initiatedBy.username = "sofka" remain intact (PR #1127).
    let idle = obj(json!({
        "apiVersion": "argoproj.io/v1alpha1",
        "kind": "Application",
        "metadata": {"name": "guestbook", "namespace": "argocd", "resourceVersion": "7"},
        "spec": {}
    }));
    let sync = argocd_sync_patch(&idle, false, &[]).unwrap();
    assert_eq!(sync["operation"]["initiatedBy"]["username"], json!("sofka"));
    assert_eq!(sync["metadata"]["resourceVersion"], json!("7"));
    let mut busy = idle;
    busy.data["operation"] = json!({"sync": {}});
    assert!(argocd_sync_patch(&busy, false, &[]).is_err());
}

#[tokio::test]
async fn argocd_suspend_retries_409_and_aggregates_multi_target_errors() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);
    let (mut app, mut rx) = test_app();
    app.cluster
        .register_kind("argoproj.io", "Application", "applications", true);
    app.switch_kind("applications");
    for name in ["app-ok", "app-err-1", "app-err-2"] {
        apply(&mut app, argocd_app(name));
    }
    app.cluster.client = recording_client(move |method, path, _query, _body| {
        if method == "GET" {
            let name = path.rsplit('/').next().unwrap();
            let rv = if attempts_clone.load(Ordering::SeqCst) == 0 {
                "1"
            } else {
                "2"
            };
            return (
                200,
                json!({
                    "apiVersion": "argoproj.io/v1alpha1",
                    "kind": "Application",
                    "metadata": {"name": name, "namespace": "argocd", "resourceVersion": rv},
                    "spec": {"syncPolicy": {"automated": {"prune": true}}}
                }),
            );
        }
        if method == "PATCH" {
            if path.ends_with("/app-ok") {
                if attempts_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (409, kube_status(409, "Conflict", "stale rv"));
                }
                return (
                    200,
                    json!({
                        "apiVersion": "argoproj.io/v1alpha1",
                        "kind": "Application",
                        "metadata": {"name": "app-ok", "namespace": "argocd"}
                    }),
                );
            }
            if path.ends_with("/app-err-1") {
                return (500, kube_status(500, "InternalError", "boom one"));
            }
            if path.ends_with("/app-err-2") {
                return (403, kube_status(403, "Forbidden", "boom two"));
            }
        }
        panic!("unexpected argocd suspend request: {method} {path}");
    });

    // Mark all 3 applications, open `t` menu, pick Suspend auto-sync.
    app.table_state.select(Some(0));
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Down)).unwrap();
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Down)).unwrap();
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Char('t'))).unwrap();
    assert_eq!(app.mode, Mode::FluxMenu);
    let suspend_idx = app
        .action_menu_items()
        .iter()
        .position(|i| i.contains("Suspend"))
        .unwrap();
    app.flux_menu_state.select(Some(suspend_idx));
    app.handle_key(press(KeyCode::Enter)).unwrap();

    drain_until_msg(&mut app, &mut rx, |app| app.flash_err).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 2, "409 must be retried");
    assert!(app.flash.contains("app-err-1"), "{}", app.flash);
    assert!(app.flash.contains("app-err-2"), "{}", app.flash);
    assert!(!app.flash.contains("app-ok"), "{}", app.flash);
}

#[tokio::test]
async fn argocd_managed_row_ordinal_guards_bounds_and_destination_normalizes_urls() {
    let (app, _rx) = test_app();
    assert_eq!(app.managed_row_ordinal(0), None);
    assert_eq!(app.managed_row_ordinal(999), None);

    // FQDN in-cluster URL with or without :443 resolves to Destination::Current.
    for server in [
        "https://kubernetes.default.svc",
        "https://kubernetes.default.svc:443",
        "https://kubernetes.default.svc.cluster.local",
        "https://kubernetes.default.svc.cluster.local:443/",
    ] {
        let dest = super::argocd::classify_destination(
            server,
            "",
            "https://prod.example.com:6443",
            |_| None,
            |_| None,
            |_| None,
        );
        assert_eq!(dest, Destination::Current, "server={server}");
    }

    // Default :443 stripped when matching current or remote cluster URLs.
    let same = super::argocd::classify_destination(
        "https://prod.example.com:443",
        "",
        "https://prod.example.com",
        |_| None,
        |_| None,
        |_| None,
    );
    assert_eq!(same, Destination::Current);

    let remote = super::argocd::classify_destination(
        "https://staging.example.com:443/",
        "",
        "https://prod.example.com",
        |ctx| (ctx == "staging").then(|| "https://staging.example.com".into()),
        |srv| {
            (super::argocd::canonical_server_url(srv) == "https://staging.example.com")
                .then(|| "staging".into())
        },
        |_| None,
    );
    assert_eq!(remote, Destination::Context("staging".into()));
}

// ---------------------------------------------------------------------------
// 6. :workloads source kind retention & prefixed store lookups
// ---------------------------------------------------------------------------

#[tokio::test]
async fn workloads_argocd_and_gitops_refresh_preserve_underlying_source_kind() {
    let (mut app, mut rx) = test_app();
    app.cluster
        .register_kind("apps", "StatefulSet", "statefulsets", true);
    app.cluster
        .register_kind("apps", "DaemonSet", "daemonsets", true);
    app.cluster
        .register_kind("argoproj.io", "Application", "applications", true);
    let deploy_json = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "web", "namespace": "default"},
        "spec": {"replicas": 1},
        "status": {"readyReplicas": 1}
    });
    let deploy_for_api = deploy_json.clone();
    let seen_deploy_gets = Arc::new(AtomicUsize::new(0));
    let seen_deploy_gets_c = Arc::clone(&seen_deploy_gets);
    app.cluster.client = recording_client(move |_method, path, _query, _body| {
        if path == "/apis/apps/v1/namespaces/default/deployments/web" {
            seen_deploy_gets_c.fetch_add(1, Ordering::SeqCst);
            return (200, deploy_for_api.clone());
        }
        (
            200,
            json!({
                "apiVersion": "argoproj.io/v1alpha1",
                "kind": "ApplicationList",
                "metadata": {},
                "items": []
            }),
        )
    });
    app.namespace = "default".into();
    type_resource_query(&mut app, "wk");
    assert!(app.workloads_active());

    let deploy = obj(deploy_json);
    app.handle_msg(Msg::NamespaceWatch {
        generation: app.generation,
        namespace: "deployments".into(),
        event: Box::new(Msg::Applied {
            generation: app.generation,
            key: crate::app::workloads::key(&deploy),
            obj: Box::new(deploy),
        }),
    });
    app.table_state.select(Some(0));

    // Open :argocd from :workloads, then press `r` after restore_workloads_identity.
    run_palette(&mut app, "argocd");
    assert_eq!(app.mode, Mode::Argocd);
    assert_eq!(
        app.argocd_source_kind.as_ref().map(|k| k.ar.kind.as_str()),
        Some("Deployment")
    );
    // `app.kind` was restored to synthetic `Workload` after handle_key.
    assert_eq!(app.kind_plural, "workloads");
    drain_until_msg(&mut app, &mut rx, |app| !app.argocd_items.is_empty()).await;
    assert_eq!(seen_deploy_gets.load(Ordering::SeqCst), 1);
    assert!(
        app.argocd_items
            .iter()
            .any(|f| f.text.contains("Deployment/web")),
        "{:?}",
        app.argocd_items.iter().map(|f| &f.text).collect::<Vec<_>>()
    );

    // Refresh via `r` keeps using Deployment, never synthetic Workload.
    app.argocd_items.clear();
    app.handle_key(press(KeyCode::Char('r'))).unwrap();
    drain_until_msg(&mut app, &mut rx, |app| !app.argocd_items.is_empty()).await;
    assert!(
        seen_deploy_gets.load(Ordering::SeqCst) >= 2,
        "both initial open and `r` refresh must fetch Deployment/web"
    );
    assert!(
        app.argocd_items
            .iter()
            .any(|f| f.text.contains("Deployment/web")),
        "{:?}",
        app.argocd_items.iter().map(|f| &f.text).collect::<Vec<_>>()
    );

    // Same for :gitops opened from :workloads.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    run_palette(&mut app, "gitops");
    assert_eq!(app.mode, Mode::Gitops);
    assert_eq!(
        app.gitops_source_kind.as_ref().map(|k| k.ar.kind.as_str()),
        Some("Deployment")
    );
    drain_until_msg(&mut app, &mut rx, |app| !app.gitops_items.is_empty()).await;
    app.gitops_items.clear();
    app.handle_key(press(KeyCode::Char('r'))).unwrap();
    drain_until_msg(&mut app, &mut rx, |app| !app.gitops_items.is_empty()).await;
    assert!(
        app.gitops_items
            .iter()
            .any(|f| f.text.contains("Deployment/web")),
        "{:?}",
        app.gitops_items.iter().map(|f| &f.text).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn workloads_pod_shell_and_container_picker_resolve_prefixed_store_key() {
    let (mut app, _rx) = test_app();
    app.namespace = "default".into();
    type_resource_query(&mut app, "wk");
    assert!(app.workloads_active());

    let pod = obj(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": "solo",
            "namespace": "default",
            "annotations": {"kubectl.kubernetes.io/default-container": "app2"}
        },
        "spec": {"containers": [{"name": "app1"}, {"name": "app2"}]},
        "status": {"phase": "Running"}
    }));
    let key = crate::app::workloads::key(&pod);
    assert_eq!(key, "pods/default/solo");
    app.handle_msg(Msg::NamespaceWatch {
        generation: app.generation,
        namespace: "pods".into(),
        event: Box::new(Msg::Applied {
            generation: app.generation,
            key: key.clone(),
            obj: Box::new(pod),
        }),
    });
    app.table_state.select(Some(0));

    // `s` opens shell using default-container `app2` resolved via `"pods/default/solo"`.
    app.handle_key(press(KeyCode::Char('s'))).unwrap();
    assert!(
        matches!(
            &app.pending,
            Some(Suspend::Shell(argv)) if argv.windows(2).any(|w| w == ["-c", "app2"])
        ),
        "expected default container app2 in shell argv"
    );
    app.pending = None;

    // `Enter` opens container picker (default-container `app2` first), and a
    // NamespaceWatch update refreshes containers live.
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.mode, Mode::Containers);
    assert_eq!(app.container_list, ["app2", "app1"]);

    let updated = obj(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": "solo",
            "namespace": "default",
            "annotations": {"kubectl.kubernetes.io/default-container": "app2"}
        },
        "spec": {"containers": [{"name": "app1"}, {"name": "app2"}, {"name": "sidecar"}]},
        "status": {"phase": "Running"}
    }));
    app.handle_msg(Msg::NamespaceWatch {
        generation: app.generation,
        namespace: "pods".into(),
        event: Box::new(Msg::Applied {
            generation: app.generation,
            key,
            obj: Box::new(updated),
        }),
    });
    assert_eq!(app.container_list, ["app2", "app1", "sidecar"]);
}

// ---------------------------------------------------------------------------
// 7. Node drain retries, (group, kind) matching, DaemonSet unification, Esc
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drain_retries_transient_list_validate_and_409_and_matches_controller_by_group_kind() {
    let list_calls = Arc::new(AtomicUsize::new(0));
    let rs_calls = Arc::new(AtomicUsize::new(0));
    let evict_calls = Arc::new(AtomicUsize::new(0));
    let evicted = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let list_c = Arc::clone(&list_calls);
    let rs_c = Arc::clone(&rs_calls);
    let evict_c = Arc::clone(&evict_calls);
    let evicted_c = Arc::clone(&evicted);

    let (mut app, mut rx) = test_app();
    app.cluster
        .register_kind("apps", "ReplicaSet", "replicasets", true);
    app.switch_kind("nodes");
    apply(
        &mut app,
        json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "node-a"}}),
    );
    app.table_state.select(Some(0));

    app.cluster.client = recording_client(move |method, path, _query, _body| {
        match (method.as_str(), path.as_str()) {
            ("PATCH", "/api/v1/nodes/node-a") => (
                200,
                json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "node-a"}}),
            ),
            ("GET", "/api/v1/pods") => {
                if list_c.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (503, kube_status(503, "ServiceUnavailable", "list busy"));
                }
                let items = if evicted_c.load(Ordering::SeqCst) {
                    vec![]
                } else {
                    // Owner apiVersion `apps/v1beta1` differs in version from discovered `apps/v1`!
                    vec![json!({
                        "apiVersion": "v1",
                        "kind": "Pod",
                        "metadata": {
                            "name": "web-1",
                            "namespace": "default",
                            "uid": "pod-uid-1",
                            "ownerReferences": [{
                                "apiVersion": "apps/v1beta1",
                                "kind": "ReplicaSet",
                                "name": "web",
                                "uid": "rs-uid",
                                "controller": true
                            }]
                        },
                        "spec": {"nodeName": "node-a"},
                        "status": {"phase": "Running"}
                    })]
                };
                (
                    200,
                    json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": items}),
                )
            }
            ("GET", "/apis/apps/v1/namespaces/default/replicasets/web") => {
                if rs_c.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (503, kube_status(503, "ServiceUnavailable", "rs busy"));
                }
                (
                    200,
                    json!({
                        "apiVersion": "apps/v1",
                        "kind": "ReplicaSet",
                        "metadata": {"name": "web", "uid": "rs-uid"}
                    }),
                )
            }
            ("POST", "/api/v1/namespaces/default/pods/web-1/eviction") => {
                if evict_c.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (409, kube_status(409, "Conflict", "retry eviction"));
                }
                evicted_c.store(true, Ordering::SeqCst);
                (201, kube_status(201, "Created", "evicted"))
            }
            other => panic!("unexpected drain request: {other:?}"),
        }
    });

    app.handle_key(press(KeyCode::Char('D'))).unwrap();
    assert_eq!(app.mode, Mode::Drain);
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Enter)).unwrap();

    drain_until_msg(&mut app, &mut rx, |app| app.drain.done).await;
    assert!(
        !app.drain.err,
        "drain should succeed after transient errors: {}",
        app.drain.message
    );
    assert!(list_calls.load(Ordering::SeqCst) >= 2);
    assert!(rs_calls.load(Ordering::SeqCst) >= 2);
    assert!(evict_calls.load(Ordering::SeqCst) >= 2);
}

#[test]
fn drain_unifies_daemonset_detection_by_controller_and_group() {
    let make_pod =
        |api_version: &str, controller: Option<bool>| -> k8s_openapi::api::core::v1::Pod {
            let mut owner = json!({
                "apiVersion": api_version,
                "kind": "DaemonSet",
                "name": "agent",
                "uid": "ds-uid"
            });
            if let Some(c) = controller {
                owner["controller"] = json!(c);
            }
            serde_json::from_value(json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "p", "namespace": "default", "ownerReferences": [owner]},
                "status": {"phase": "Running"}
            }))
            .unwrap()
        };

    let apps_ctrl = make_pod("apps/v1", Some(true));
    assert!(is_daemonset_pod(&apps_ctrl));
    assert!(!drainable_pod(&apps_ctrl));

    let ext_ctrl = make_pod("extensions/v1beta1", Some(true));
    assert!(is_daemonset_pod(&ext_ctrl));
    assert!(!drainable_pod(&ext_ctrl));

    let non_ctrl = make_pod("apps/v1", Some(false));
    assert!(!is_daemonset_pod(&non_ctrl));
    assert!(drainable_pod(&non_ctrl));

    let foreign_group = make_pod("custom.example.io/v1", Some(true));
    assert!(!is_daemonset_pod(&foreign_group));
    assert!(drainable_pod(&foreign_group));
}

#[tokio::test]
async fn drain_esc_on_plain_and_typed_confirmation_preserves_drain_mode_and_options() {
    let (mut app, _rx, _api) = drain_app(DrainApiState::default());
    app.handle_key(press(KeyCode::Char('D'))).unwrap();
    assert_eq!(app.mode, Mode::Drain);

    // Toggle force (field 1) and delete_emptydir (field 2).
    app.handle_key(press(KeyCode::Down)).unwrap();
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Down)).unwrap();
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    assert!(app.drain.options.force);
    assert!(app.drain.options.delete_emptydir);

    // Plain confirmation -> Esc returns to Mode::Drain with options preserved.
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Drain);
    assert!(app.drain.options.force);
    assert!(app.drain.options.delete_emptydir);

    // Typed guardrail confirmation -> Esc also returns to Mode::Drain with options preserved.
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["drain".into()],
        confirmation: Some("type-resource-name".into()),
        ..Default::default()
    }];
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.mode, Mode::Prompt);
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Drain);
    assert!(app.drain.options.force);
    assert!(app.drain.options.delete_emptydir);
}

// ---------------------------------------------------------------------------
// 8. :can-i subresource splitting, -n flag parsing, bad flag rejection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn can_i_splits_subresource_parses_namespace_flag_and_rejects_bad_flags() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen_log = Arc::clone(&seen);
    let (mut app, mut rx) = test_app();
    app.namespace = "default".into();
    app.cluster.client = recording_client(move |method, path, _query, body| {
        assert_eq!(method, "POST");
        assert_eq!(
            path,
            "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews"
        );
        seen_log.lock().unwrap().push(body);
        (
            201,
            json!({
                "apiVersion": "authorization.k8s.io/v1",
                "kind": "SelfSubjectAccessReview",
                "status": {"allowed": true}
            }),
        )
    });

    run_palette(&mut app, "can-i create pods/exec -n kube-system");
    drain_until_msg(&mut app, &mut rx, |app| app.flash.contains("yes")).await;
    {
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let attrs = &reqs[0]["spec"]["resourceAttributes"];
        assert_eq!(attrs["verb"], json!("create"));
        assert_eq!(attrs["resource"], json!("pods"));
        assert_eq!(attrs["subresource"], json!("exec"));
        assert_eq!(attrs["namespace"], json!("kube-system"));
    }

    // `-A` checks cluster-wide (namespace omitted).
    app.flash.clear();
    run_palette(&mut app, "can-i get pods -A");
    drain_until_msg(&mut app, &mut rx, |app| app.flash.contains("yes")).await;
    {
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs[1]["spec"]["resourceAttributes"]
                .get("namespace")
                .is_none()
        );
    }

    // Malformed flags warn cleanly and send zero requests.
    for bad in [
        "can-i get pods -n",
        "can-i get pods --unknown",
        "can-i get pods/",
    ] {
        run_palette(&mut app, bad);
        assert!(app.flash_err, "{bad}: {}", app.flash);
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
}

// ---------------------------------------------------------------------------
// 10. :debug-clean ownership/guardrails/journal/retry, bulk error aggregation,
//     navigation API group guards, NamespaceWatch selection, notify bounds
// ---------------------------------------------------------------------------

#[tokio::test]
async fn debug_clean_targets_only_sofka_pods_obeys_guardrails_journals_and_retains_failures() {
    let fail_delete = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail_flag = Arc::clone(&fail_delete);
    let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deleted_log = Arc::clone(&deleted);

    let (mut app, mut rx) = app_with_node();
    // Trigger node debug through `handle_key` (`:debug` -> Confirm -> Enter).
    run_palette(&mut app, "debug");
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Enter)).unwrap();

    let Some(Suspend::Shell(argv)) = app.pending.take() else {
        panic!("expected node debug shell suspend");
    };
    let c_idx = argv.iter().position(|a| a == "-c").expect("missing -c");
    let own_container = argv[c_idx + 1].clone();
    assert!(own_container.starts_with("sofka-dbg-"), "{own_container}");
    assert_eq!(app.launched_node_debuggers.len(), 1);
    assert_eq!(app.launched_node_debuggers[0].container, own_container);

    // Guardrail `delete` on `pods` blocks :debug-clean when denied.
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["delete".into()],
        resources: vec!["pods".into()],
        deny: true,
        ..Default::default()
    }];
    run_palette(&mut app, "debug-clean");
    assert!(app.flash.contains("blocked by guardrail"), "{}", app.flash);
    assert_eq!(app.mode, Mode::Table);

    // Typed confirmation guardrail applies to :debug-clean.
    app.guardrails[0].deny = false;
    app.guardrails[0].confirmation = Some("type-resource-name".into());
    run_palette(&mut app, "debug-clean");
    assert_eq!(app.mode, Mode::Prompt);
    app.handle_key(press(KeyCode::Esc)).unwrap();
    app.guardrails.clear();

    // API returns BOTH sofka's debugger pod and another operator's debugger pod on the same node.
    let own_c = own_container.clone();
    app.cluster.client = recording_client(move |method, path, _query, _body| {
        match (method.as_str(), path.as_str()) {
            ("GET", "/api/v1/namespaces/default/pods") => (
                200,
                json!({
                    "apiVersion": "v1",
                    "kind": "PodList",
                    "metadata": {},
                    "items": [
                        {
                            "apiVersion": "v1",
                            "kind": "Pod",
                            "metadata": {"name": "node-debugger-node-1-own", "namespace": "default"},
                            "spec": {"containers": [{"name": own_c}]}
                        },
                        {
                            "apiVersion": "v1",
                            "kind": "Pod",
                            "metadata": {"name": "node-debugger-node-1-other", "namespace": "default"},
                            "spec": {"containers": [{"name": "debugger-other"}]}
                        }
                    ]
                }),
            ),
            ("DELETE", "/api/v1/namespaces/default/pods/node-debugger-node-1-own") => {
                if fail_flag.load(Ordering::SeqCst) {
                    (500, kube_status(500, "InternalError", "delete failed"))
                } else {
                    deleted_log.lock().unwrap().push(path);
                    (200, kube_status(200, "OK", "deleted"))
                }
            }
            ("DELETE", "/api/v1/namespaces/default/pods/node-debugger-node-1-other") => {
                panic!("must never delete another operator's node debugger pod");
            }
            other => panic!("unexpected debug-clean request: {other:?}"),
        }
    });

    // Attempt 1: DELETE fails -> launched_node_debuggers is retained for retry!
    run_palette(&mut app, "debug-clean");
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Enter)).unwrap();
    drain_until_msg(&mut app, &mut rx, |app| app.flash_err).await;
    assert_eq!(
        app.launched_node_debuggers.len(),
        1,
        "failed cleanup must retain debugger entry for retry"
    );

    // Attempt 2: DELETE succeeds -> only sofka's pod deleted, journaled, entry cleared.
    fail_delete.store(false, Ordering::SeqCst);
    run_palette(&mut app, "debug-clean");
    app.handle_key(press(KeyCode::Enter)).unwrap();
    drain_until_msg(&mut app, &mut rx, |app| {
        app.launched_node_debuggers.is_empty()
    })
    .await;
    assert_eq!(
        deleted.lock().unwrap().as_slice(),
        ["/api/v1/namespaces/default/pods/node-debugger-node-1-own"]
    );
    assert!(
        app.journal
            .lines()
            .iter()
            .any(|line| line.contains("debug-clean")),
        "debug-clean must be recorded in the action journal: {:?}",
        app.journal.lines()
    );

    // A stale-generation Msg::DebuggersCleaned still prunes cleaned entries
    // without overwriting the current view's flash.
    let stale_entry = LaunchedNodeDebugger {
        namespace: "default".into(),
        node: "node-2".into(),
        container: "sofka-dbg-stale".into(),
    };
    app.launched_node_debuggers.push(stale_entry.clone());
    app.flash = "keep me".into();
    let claim = app.claim_status("other");
    app.flash = "keep me".into();
    app.handle_msg(Msg::DebuggersCleaned {
        generation: app.generation.wrapping_add(1),
        claim,
        deleted: 1,
        failed: Vec::new(),
        cleaned: vec![stale_entry],
    });
    assert!(app.launched_node_debuggers.is_empty());
    assert_eq!(app.flash, "keep me");
}

#[tokio::test]
async fn bulk_mutations_aggregate_all_errors_into_one_flash() {
    // 1. Bulk delete
    let (mut app, mut rx) = app_with_two_marked_pods();
    app.cluster.client = recording_client(|method, path, _query, _body| {
        assert_eq!(method, "DELETE");
        let name = path.rsplit('/').next().unwrap();
        (
            403,
            kube_status(403, "Forbidden", &format!("denied {name}")),
        )
    });
    app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Enter)).unwrap();
    drain_until_msg(&mut app, &mut rx, |app| app.flash_err).await;
    assert!(app.flash.contains("delete a failed"), "{}", app.flash);
    assert!(app.flash.contains("delete b failed"), "{}", app.flash);

    // 2. Bulk CronJob trigger
    let (mut app, mut rx) = test_app();
    app.switch_kind("cronjobs");
    for name in ["nightly", "hourly"] {
        apply(
            &mut app,
            json!({
                "apiVersion": "batch/v1",
                "kind": "CronJob",
                "metadata": {"name": name, "namespace": "default"},
                "spec": {"schedule": "0 * * * *", "jobTemplate": {"spec": {}}}
            }),
        );
    }
    app.cluster.client = recording_client(|method, _path, _query, body| {
        assert_eq!(method, "POST");
        let name = body["metadata"]["name"].as_str().unwrap_or("");
        (
            500,
            kube_status(500, "InternalError", &format!("fail {name}")),
        )
    });
    app.table_state.select(Some(0));
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Down)).unwrap();
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Char('t'))).unwrap();
    let trigger_idx = app
        .action_menu_items()
        .iter()
        .position(|i| i.contains("Trigger"))
        .unwrap();
    app.flux_menu_state.select(Some(trigger_idx));
    app.handle_key(press(KeyCode::Enter)).unwrap();
    drain_until_msg(&mut app, &mut rx, |app| app.flash_err).await;
    assert!(app.flash.contains("hourly"), "{}", app.flash);
    assert!(app.flash.contains("nightly"), "{}", app.flash);

    // 3. Bulk Helm uninstall
    let (mut app, mut rx) = test_app();
    app.helm_runner = Arc::new(|argv| {
        Box::pin(async move { Err(format!("boom {}", argv.get(4).cloned().unwrap_or_default())) })
    });
    app.open_helm_releases();
    for rel in ["alpha", "beta"] {
        apply(&mut app, helm_release_secret(rel, "default", 1, "deployed"));
    }
    app.table_state.select(Some(0));
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Down)).unwrap();
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Enter)).unwrap();
    drain_until_msg(&mut app, &mut rx, |app| app.flash_err).await;
    assert!(app.flash.contains("alpha"), "{}", app.flash);
    assert!(app.flash.contains("beta"), "{}", app.flash);
}

#[tokio::test]
async fn navigation_builtin_drills_require_matching_api_group() {
    let colliding = [
        ("serving.knative.dev", "Service", "services"),
        ("ray.io", "Job", "jobs"),
        ("other.example.io", "HelmRelease", "helmreleases"),
        ("custom.example.io", "Deployment", "deployments"),
        ("custom.example.io", "Role", "roles"),
    ];
    for (group, kind, plural) in colliding {
        let (mut app, _rx) = test_app();
        app.cluster.register_kind(group, kind, plural, true);
        app.switch_kind(&format!("{plural}.{group}"));
        apply(
            &mut app,
            json!({
                "apiVersion": format!("{group}/v1"),
                "kind": kind,
                "metadata": {"name": "demo", "namespace": "default"},
                "spec": {"selector": {"matchLabels": {"app": "demo"}}}
            }),
        );
        app.table_state.select(Some(0));
        app.handle_key(press(KeyCode::Enter)).unwrap();
        assert_eq!(
            app.mode,
            Mode::Detail,
            "colliding CRD {plural}.{group} must open YAML detail, not built-in drill"
        );
    }
}

#[tokio::test]
async fn namespace_watch_preserves_selection_across_faults_filter_updates() {
    let (mut app, _rx) = test_app();
    app.switch_kind("pods");
    // Enable faults filter (`Ctrl+Z`).
    app.handle_key(ctrl(KeyCode::Char('z'))).unwrap();
    assert!(app.faults_filter_active());

    let broken = |name: &str| {
        obj(json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": name, "namespace": "default"},
            "status": {"phase": "Failed"}
        }))
    };
    for name in ["pod-b", "pod-c"] {
        app.handle_msg(Msg::NamespaceWatch {
            generation: app.generation,
            namespace: "default".into(),
            event: Box::new(Msg::Applied {
                generation: app.generation,
                key: format!("default/{name}"),
                obj: Box::new(broken(name)),
            }),
        });
    }
    // Select pod-c (row 1).
    app.table_state.select(Some(1));
    assert_eq!(
        app.selected_ref().and_then(|o| o.metadata.name.as_deref()),
        Some("pod-c")
    );

    // Insert pod-a (sorts before pod-b and pod-c) via NamespaceWatch.
    app.handle_msg(Msg::NamespaceWatch {
        generation: app.generation,
        namespace: "default".into(),
        event: Box::new(Msg::Applied {
            generation: app.generation,
            key: "default/pod-a".into(),
            obj: Box::new(broken("pod-a")),
        }),
    });
    assert_eq!(
        app.selected_ref().and_then(|o| o.metadata.name.as_deref()),
        Some("pod-c"),
        "NamespaceWatch must preserve cursor on pod-c"
    );
}

#[tokio::test]
async fn notify_drops_stale_messages_after_toggle_off_and_bounds_concurrency() {
    let (mut app, _rx) = app_with_pod();
    run_palette(&mut app, "notify");
    assert_eq!(app.notify_tasks.len(), 1);
    let id = app.notify_tasks.keys().next().unwrap().clone();

    // Toggle off -> late Msg::Notify with same epoch is ignored.
    run_palette(&mut app, "notify");
    assert!(app.notify_tasks.is_empty());
    app.flash.clear();
    app.pending_notify.clear();
    app.handle_msg(Msg::Notify {
        epoch: app.notify_epoch,
        id,
        text: "pod/web: Ready True → False".into(),
    });
    assert!(app.flash.is_empty(), "stale notify leaked: {}", app.flash);
    assert!(app.pending_notify.is_empty());

    // Saturate notify_permits: run_notify_command drops excess spawns instead of failing/unbounded spawning.
    app.notify_cfg.command = vec!["nonexistent-sofka-notify-bin-xyz".into(), "$MESSAGE".into()];
    let permits: Vec<_> = (0..super::notify::NOTIFY_MAX_CONCURRENT)
        .map(|_| app.notify_permits.clone().try_acquire_owned().unwrap())
        .collect();
    app.flash.clear();
    app.run_notify_command("burst");
    // Because all permits are held, spawn was skipped cleanly (no spawn-failure flash).
    assert!(
        app.flash.is_empty(),
        "expected spawn to be throttled while permits saturated: {}",
        app.flash
    );
    drop(permits);
    // Once permits are released, a command runs (and flashes because binary doesn't exist).
    app.run_notify_command("after-release");
    assert!(app.flash.contains("notify command"), "{}", app.flash);
}
