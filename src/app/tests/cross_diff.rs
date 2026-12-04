use super::*;
use crate::store::CrossDiffOutcome;

fn deployment(name: &str, ns: &str, rv: &str, replicas: i64) -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": name,
            "namespace": ns,
            "resourceVersion": rv,
            "managedFields": [{"manager": "kubectl"}],
        },
        "spec": {
            "replicas": replicas,
        },
    })
}

fn run_palette(app: &mut App, text: &str) {
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    type_in_palette(app, text);
    app.handle_key(press(KeyCode::Enter)).unwrap();
}

fn mock_cluster_with_response(
    context: &str,
    status: u16,
    body: Value,
) -> (Cluster, mpsc::UnboundedReceiver<String>) {
    let (req_tx, req_rx) = mpsc::unbounded_channel();
    let mut cluster = Cluster::fake_with_context(context);
    cluster.client = kube::Client::new(
        tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let req_tx = req_tx.clone();
            let body = body.clone();
            async move {
                let _ = req_tx.send(request.uri().path().to_string());
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(status)
                        .body(http_body_util::Full::new(hyper::body::Bytes::from(
                            body.to_string(),
                        )))
                        .unwrap(),
                )
            }
        }),
        "default",
    );
    (cluster, req_rx)
}

fn helm_release_with_manifest(
    release: &str,
    ns: &str,
    revision: i64,
    replicas: i64,
    manifest: &str,
) -> Value {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    let release_json = json!({
        "name": release,
        "namespace": ns,
        "version": revision,
        "info": {
            "status": "deployed",
            "description": format!("revision {revision}"),
            "last_deployed": "2026-01-15T10:30:00Z",
            "notes": "",
        },
        "chart": {
            "metadata": { "name": "mychart", "version": "1.0.0", "appVersion": "2.0.0" },
        },
        "config": { "replicaCount": replicas },
        "manifest": manifest,
    })
    .to_string();

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(release_json.as_bytes()).unwrap();
    let gzipped = gz.finish().unwrap();
    let helm_b64 = BASE64.encode(gzipped);
    let wire_b64 = BASE64.encode(helm_b64);

    json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "type": "helm.sh/release.v1",
        "metadata": {
            "name": format!("sh.helm.release.v1.{release}.v{revision}"),
            "namespace": ns,
            "labels": {
                "owner": "helm",
                "name": release,
                "version": revision.to_string(),
                "status": "deployed",
            },
        },
        "data": { "release": wire_b64 },
    })
}

#[test]
fn parse_cross_diff_args_handles_valid_and_invalid_forms() {
    assert_eq!(
        details::parse_cross_diff_args("@staging"),
        Ok(details::CrossDiffTarget {
            context: "staging".into(),
            namespace: None,
        })
    );
    assert_eq!(
        details::parse_cross_diff_args("  @prod-eu   payments  "),
        Ok(details::CrossDiffTarget {
            context: "prod-eu".into(),
            namespace: Some("payments".into()),
        })
    );
    for invalid in ["", "@", "staging", "@a @b", "@a ns extra", "@a all", "@a *"] {
        assert!(
            details::parse_cross_diff_args(invalid).is_err(),
            "expected error for {invalid:?}"
        );
    }
}

#[tokio::test]
async fn two_marked_rows_diff_directly_as_static_diff() {
    let (mut app, _rx) = test_app();
    app.switch_kind("deployments");
    apply(&mut app, deployment("api", "default", "10", 2));
    apply(&mut app, deployment("web", "default", "20", 5));
    app.table_state.select(Some(0));

    // Mark both rows with Space.
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.handle_key(press(KeyCode::Down)).unwrap();
    app.handle_key(press(KeyCode::Char(' '))).unwrap();

    run_palette(&mut app, "diff");

    assert_eq!(app.mode, Mode::Diff);
    assert!(!app.resource_refresh_available());
    assert!(app.detail.title.contains("api"), "{}", app.detail.title);
    assert!(app.detail.title.contains("web"), "{}", app.detail.title);
    assert_eq!(
        app.detail.lines.front().map(String::as_str),
        Some("--- default/api")
    );
    assert_eq!(
        app.detail.lines.get(1).map(String::as_str),
        Some("+++ default/web")
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('-') && l.contains("replicas: 2")),
        "{:?}",
        app.detail.lines
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('+') && l.contains("replicas: 5")),
        "{:?}",
        app.detail.lines
    );
    assert!(
        !app.detail
            .lines
            .iter()
            .any(|l| l.contains("resourceVersion") || l.contains("managedFields")),
        "{:?}",
        app.detail.lines
    );

    // Auto-refresh is unavailable for static two-object diffs.
    app.handle_key(press(KeyCode::Char('r'))).unwrap();
    assert!(app.flash_err);
    assert!(app.flash.contains("unavailable"), "{}", app.flash);

    // Esc returns cleanly to the table.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);
}

#[tokio::test]
async fn more_than_two_marked_rows_warns_on_diff() {
    let (mut app, _rx) = test_app();
    app.switch_kind("deployments");
    apply(&mut app, deployment("a", "default", "1", 1));
    apply(&mut app, deployment("b", "default", "2", 2));
    apply(&mut app, deployment("c", "default", "3", 3));
    app.table_state.select(Some(0));

    for _ in 0..3 {
        app.handle_key(press(KeyCode::Char(' '))).unwrap();
        app.handle_key(press(KeyCode::Down)).unwrap();
    }

    run_palette(&mut app, "diff");

    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash_err);
    assert_eq!(app.flash, "mark exactly two rows to compare with :diff");
}

#[tokio::test]
async fn filtered_marks_only_count_visible_rows_for_two_object_diff() {
    let (mut app, _rx) = test_app();
    app.switch_kind("deployments");
    apply(&mut app, deployment("api-a", "default", "1", 1));
    apply(&mut app, deployment("api-b", "default", "2", 4));
    apply(&mut app, deployment("worker", "default", "3", 9));
    app.table_state.select(Some(0));

    for _ in 0..3 {
        app.handle_key(press(KeyCode::Char(' '))).unwrap();
        app.handle_key(press(KeyCode::Down)).unwrap();
    }

    // Filter down to only the two `api-` rows.
    app.filter = "api-".into();
    app.invalidate_rows();

    run_palette(&mut app, "diff");

    assert_eq!(app.mode, Mode::Diff);
    assert_eq!(
        app.detail.lines.front().map(String::as_str),
        Some("--- default/api-a")
    );
    assert_eq!(
        app.detail.lines.get(1).map(String::as_str),
        Some("+++ default/api-b")
    );
}

#[tokio::test]
async fn helm_history_two_marked_revisions_diff_decoded_values_and_manifests() {
    let (mut app, _rx) = test_app();
    run_palette(&mut app, "helm");
    apply(
        &mut app,
        helm_release_with_manifest(
            "myrel",
            "default",
            3,
            3,
            "kind: ConfigMap\ndata:\n  v: '3'\n",
        ),
    );
    app.table_state.select(Some(0));
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.kind_plural, "helmhistory");

    apply(
        &mut app,
        helm_release_with_manifest(
            "myrel",
            "default",
            1,
            1,
            "kind: ConfigMap\ndata:\n  v: '1'\n",
        ),
    );
    apply(
        &mut app,
        helm_release_with_manifest(
            "myrel",
            "default",
            2,
            2,
            "kind: ConfigMap\ndata:\n  v: '2'\n",
        ),
    );
    apply(
        &mut app,
        helm_release_with_manifest(
            "myrel",
            "default",
            3,
            3,
            "kind: ConfigMap\ndata:\n  v: '3'\n",
        ),
    );

    // Mark revision 3 first, then revision 1; diff should still order v1 -> v3.
    let idx_v3 = app
        .rows()
        .iter()
        .position(|o| crate::helm::revision(o) == Some(3))
        .unwrap();
    let idx_v1 = app
        .rows()
        .iter()
        .position(|o| crate::helm::revision(o) == Some(1))
        .unwrap();
    app.table_state.select(Some(idx_v3));
    app.handle_key(press(KeyCode::Char(' '))).unwrap();
    app.table_state.select(Some(idx_v1));
    app.handle_key(press(KeyCode::Char(' '))).unwrap();

    run_palette(&mut app, "diff");

    assert_eq!(app.mode, Mode::Diff);
    assert!(!app.resource_refresh_available());
    assert!(
        app.detail.title.contains("myrel") && app.detail.title.contains("v1 → v3"),
        "{}",
        app.detail.title
    );
    assert_eq!(
        app.detail.lines.front().map(String::as_str),
        Some("--- default/myrel v1")
    );
    assert_eq!(
        app.detail.lines.get(1).map(String::as_str),
        Some("+++ default/myrel v3")
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('-') && l.contains("replicaCount: 1")),
        "{:?}",
        app.detail.lines
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('+') && l.contains("replicaCount: 3")),
        "{:?}",
        app.detail.lines
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('-') && l.contains("v: '1'")),
        "{:?}",
        app.detail.lines
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('+') && l.contains("v: '3'")),
        "{:?}",
        app.detail.lines
    );
}

#[tokio::test]
async fn diff_at_context_completes_and_cycles_like_resource_at_context() {
    for (next, previous) in [
        (KeyCode::Down, KeyCode::Up),
        (KeyCode::Tab, KeyCode::BackTab),
    ] {
        let (mut app, _rx) = test_app();
        app.switch_kind("deployments");
        apply(&mut app, deployment("web", "default", "1", 2));
        app.table_state.select(Some(0));
        app.all_contexts = vec!["gke-east".into(), "gke-west".into()];
        let generation = app.generation;

        app.handle_key(press(KeyCode::Char(':'))).unwrap();
        type_in_palette(&mut app, "diff @gke");
        assert!(
            app.cmd_suggestions
                .iter()
                .all(|s| s.kind == SuggestKind::Context)
                && app.cmd_suggestions.len() == 2
        );

        for (key, expected) in [
            (next, "diff @gke-west"),
            (next, "diff @gke-east"),
            (previous, "diff @gke-west"),
        ] {
            app.handle_key(press(key)).unwrap();
            assert_eq!(app.command, expected);
            assert_eq!(app.mode, Mode::Command);
            assert_eq!(app.generation, generation);
            assert_eq!(app.cluster.context, "test");
        }

        // Adding a namespace clears context suggestions cleanly.
        type_in_palette(&mut app, " canary");
        assert!(app.cmd_suggestions.is_empty());
        assert_eq!(app.command, "diff @gke-west canary");

        // Esc cancels without mutating context.
        app.handle_key(press(KeyCode::Esc)).unwrap();
        assert_eq!(app.mode, Mode::Table);
        assert_eq!(app.cluster.context, "test");
    }
}

#[tokio::test]
async fn diff_at_context_validates_unknown_and_malformed_inputs_before_spawning() {
    let (mut app, _rx) = test_app();
    app.switch_kind("deployments");
    apply(&mut app, deployment("web", "default", "1", 2));
    app.table_state.select(Some(0));
    app.all_contexts = vec!["prod".into(), "staging".into()];

    // Bare `@` without navigating rejects as usage.
    run_palette(&mut app, "diff @");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash_err);
    assert!(
        app.flash.contains("usage: :diff @<context>"),
        "{}",
        app.flash
    );

    // Unknown context is rejected before spawning.
    run_palette(&mut app, "diff @does-not-exist");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash_err);
    assert_eq!(app.flash, "unknown context 'does-not-exist'");
    assert!(app.cross_diff_task.is_none());

    // Same context and same namespace warns instead of diffing against self.
    run_palette(&mut app, "diff @test");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash_err);
    assert!(app.flash.contains("already viewing"), "{}", app.flash);
    assert!(app.cross_diff_task.is_none());

    // Cluster-scoped resource rejects an explicit namespace argument.
    app.switch_kind("nodes");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"}
        }),
    );
    app.table_state.select(Some(0));
    run_palette(&mut app, "diff @staging default");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash_err);
    assert!(app.flash.contains("cluster-scoped"), "{}", app.flash);
    assert!(app.cross_diff_task.is_none());
}

#[tokio::test]
async fn cross_context_diff_fetches_counterpart_and_renders_unified_diff() {
    let (mut app, mut rx) = test_app();
    app.switch_kind("deployments");
    apply(&mut app, deployment("web", "default", "1", 2));
    app.table_state.select(Some(0));
    app.all_contexts = vec!["staging".into()];

    let (remote_cluster, mut requests) =
        mock_cluster_with_response("staging", 200, deployment("web", "canary", "99", 5));
    let remote = Arc::new(std::sync::Mutex::new(Some(remote_cluster)));
    app.cross_diff_connector = Some(Arc::new(move |ctx| {
        assert_eq!(ctx, "staging");
        let cluster = remote.lock().unwrap().take().expect("single connect");
        Box::pin(async move { Ok(cluster) })
    }));

    run_palette(&mut app, "diff @staging canary");

    // Loading state opens immediately without changing active context.
    assert_eq!(app.mode, Mode::Diff);
    assert_eq!(app.cluster.context, "test");
    assert!(!app.resource_refresh_available());
    assert!(app.detail.title.contains("loading"), "{}", app.detail.title);
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.contains("Fetching staging/canary/web")),
        "{:?}",
        app.detail.lines
    );

    let msg = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let m = rx.recv().await.expect("channel open");
            if matches!(m, Msg::CrossDiff { .. }) {
                break m;
            }
        }
    })
    .await
    .expect("cross-diff message");

    assert_eq!(
        requests.recv().await.as_deref(),
        Some("/apis/apps/v1/namespaces/canary/deployments/web")
    );

    app.handle_msg(msg);

    assert_eq!(app.mode, Mode::Diff);
    assert_eq!(app.cluster.context, "test");
    assert!(!app.flash_err);
    assert_eq!(
        app.detail.title,
        "web — diff (test/default/web → staging/canary/web)"
    );
    assert_eq!(
        app.detail.lines.front().map(String::as_str),
        Some("--- test/default/web")
    );
    assert_eq!(
        app.detail.lines.get(1).map(String::as_str),
        Some("+++ staging/canary/web")
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('-') && l.contains("replicas: 2")),
        "{:?}",
        app.detail.lines
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('+') && l.contains("replicas: 5")),
        "{:?}",
        app.detail.lines
    );
}

#[tokio::test]
async fn cross_context_diff_reports_identical_objects_and_errors() {
    // 1. Identical objects across contexts.
    let (mut app, mut rx) = test_app();
    app.switch_kind("deployments");
    apply(&mut app, deployment("web", "default", "1", 3));
    app.table_state.select(Some(0));
    app.all_contexts = vec!["staging".into()];

    let (remote_cluster, _requests) =
        mock_cluster_with_response("staging", 200, deployment("web", "default", "999", 3));
    let remote = Arc::new(std::sync::Mutex::new(Some(remote_cluster)));
    app.cross_diff_connector = Some(Arc::new(move |_| {
        let cluster = remote.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(cluster) })
    }));

    run_palette(&mut app, "diff @staging");
    let msg = loop {
        let m = rx.recv().await.unwrap();
        if matches!(m, Msg::CrossDiff { .. }) {
            break m;
        }
    };
    app.handle_msg(msg);

    assert_eq!(app.mode, Mode::Diff);
    assert!(!app.flash_err);
    assert_eq!(
        app.flash,
        "no diff: test/default/web matches staging/default/web"
    );

    // 2. Remote 404 not found.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    let not_found = json!({
        "kind": "Status",
        "apiVersion": "v1",
        "status": "Failure",
        "message": "deployments.apps \"web\" not found",
        "reason": "NotFound",
        "code": 404
    });
    let (remote_cluster, _requests) = mock_cluster_with_response("staging", 404, not_found);
    let remote = Arc::new(std::sync::Mutex::new(Some(remote_cluster)));
    app.cross_diff_connector = Some(Arc::new(move |_| {
        let cluster = remote.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(cluster) })
    }));

    run_palette(&mut app, "diff @staging");
    let msg = loop {
        let m = rx.recv().await.unwrap();
        if matches!(m, Msg::CrossDiff { .. }) {
            break m;
        }
    };
    app.handle_msg(msg);

    assert_eq!(app.mode, Mode::Diff);
    assert!(app.flash_err);
    assert_eq!(app.flash, "staging/default/web not found");
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.contains("staging/default/web not found")),
        "{:?}",
        app.detail.lines
    );

    // 3. Remote connection error redacts embedded credentials.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    app.cross_diff_connector = Some(Arc::new(|_| {
        Box::pin(async {
            Err(anyhow::anyhow!(
                "connect failed for https://user:supersecret@10.0.0.1:6443"
            ))
        })
    }));
    run_palette(&mut app, "diff @staging");
    let msg = loop {
        let m = rx.recv().await.unwrap();
        if matches!(m, Msg::CrossDiff { .. }) {
            break m;
        }
    };
    app.handle_msg(msg);

    assert!(app.flash_err);
    assert!(!app.flash.contains("supersecret"), "{}", app.flash);
    assert!(
        app.detail.lines.iter().all(|l| !l.contains("supersecret")),
        "{:?}",
        app.detail.lines
    );
}

#[tokio::test]
async fn cross_context_diff_rejects_stale_context_epoch_and_cancelled_responses() {
    let (mut app, _rx) = test_app();
    app.switch_kind("deployments");
    apply(&mut app, deployment("web", "default", "1", 2));
    app.table_state.select(Some(0));
    app.all_contexts = vec!["staging".into()];

    // Keep the connector pending so we can switch contexts while in flight.
    app.cross_diff_connector = Some(Arc::new(|_| Box::pin(std::future::pending())));
    run_palette(&mut app, "diff @staging");
    assert_eq!(app.mode, Mode::Diff);
    let stale_epoch = app.context_epoch;
    let stale_generation = app.generation;
    let stale_request = app.cross_diff_request;
    let stale_claim = app.cross_diff_claim.unwrap();

    // Context switch advances context_epoch and cancels pending cross-diff.
    app.apply_context_switch(
        "other".into(),
        Box::new(Cluster::fake_with_context("other")),
    );
    assert_eq!(app.context_epoch, stale_epoch + 1);
    assert!(app.cross_diff_task.is_none());

    // Delivering the stale Msg::CrossDiff must not touch the UI, even if
    // the new context also has Mode::Diff open.
    app.detail = Scrollable::doc("current-diff".into(), vec![" current".into()]);
    app.mode = Mode::Diff;
    app.handle_msg(Msg::CrossDiff {
        epoch: stale_epoch,
        generation: stale_generation,
        request: stale_request,
        claim: stale_claim,
        title: "web — diff (test/default/web → staging/default/web)".into(),
        result: Ok(CrossDiffOutcome {
            lines: vec![
                "--- test/default/web".into(),
                "+++ staging/default/web".into(),
            ],
            identical: false,
            summary: String::new(),
        }),
    });
    assert_eq!(app.detail.title, "current-diff");
    assert_eq!(
        app.detail.lines.front().map(String::as_str),
        Some(" current")
    );

    // Same epoch + generation, but user left Diff with Esc while loading:
    // late response is also dropped.
    app.switch_kind("deployments");
    apply(&mut app, deployment("web", "default", "1", 2));
    app.table_state.select(Some(0));
    app.all_contexts = vec!["staging".into()];
    app.cross_diff_connector = Some(Arc::new(|_| Box::pin(std::future::pending())));
    run_palette(&mut app, "diff @staging");
    assert_eq!(app.mode, Mode::Diff);
    let epoch = app.context_epoch;
    let generation = app.generation;
    let request = app.cross_diff_request;
    let claim = app.cross_diff_claim.unwrap();

    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);
    assert!(app.cross_diff_task.is_none());

    app.handle_msg(Msg::CrossDiff {
        epoch,
        generation,
        request,
        claim,
        title: "stale".into(),
        result: Ok(CrossDiffOutcome {
            lines: vec!["+stale".into()],
            identical: false,
            summary: String::new(),
        }),
    });
    assert_eq!(app.mode, Mode::Table);
    assert_ne!(app.detail.title, "stale");
}

#[tokio::test]
async fn cross_context_diff_keeps_secret_data_base64_encoded() {
    let (mut app, mut rx) = test_app();
    app.switch_kind("secrets");
    let secret = |rv: &str, encoded: &str| {
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "db-creds", "namespace": "default", "resourceVersion": rv},
            "type": "Opaque",
            "data": {"password": encoded},
        })
    };
    // "old-secret" -> b2xkLXNlY3JldA==, "new-secret" -> bmV3LXNlY3JldA==
    apply(&mut app, secret("1", "b2xkLXNlY3JldA=="));
    app.table_state.select(Some(0));
    app.all_contexts = vec!["prod".into()];

    let (remote_cluster, _requests) =
        mock_cluster_with_response("prod", 200, secret("2", "bmV3LXNlY3JldA=="));
    let remote = Arc::new(std::sync::Mutex::new(Some(remote_cluster)));
    app.cross_diff_connector = Some(Arc::new(move |_| {
        let cluster = remote.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(cluster) })
    }));

    run_palette(&mut app, "diff @prod");
    let msg = loop {
        let m = rx.recv().await.unwrap();
        if matches!(m, Msg::CrossDiff { .. }) {
            break m;
        }
    };
    app.handle_msg(msg);

    assert_eq!(app.mode, Mode::Diff);
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('-') && l.contains("b2xkLXNlY3JldA==")),
        "{:?}",
        app.detail.lines
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('+') && l.contains("bmV3LXNlY3JldA==")),
        "{:?}",
        app.detail.lines
    );
    assert!(
        app.detail
            .lines
            .iter()
            .all(|l| !l.contains("old-secret") && !l.contains("new-secret")),
        "Secret data must not be decoded in :diff: {:?}",
        app.detail.lines
    );
}

#[tokio::test]
async fn same_context_cross_namespace_diff_uses_current_client() {
    let (mut app, mut rx) = test_app();
    app.switch_kind("deployments");
    apply(&mut app, deployment("web", "default", "1", 2));
    app.table_state.select(Some(0));

    let (local_cluster, mut requests) =
        mock_cluster_with_response("test", 200, deployment("web", "staging", "2", 4));
    app.cluster.client = local_cluster.client;

    run_palette(&mut app, "diff @test staging");

    let msg = loop {
        let m = rx.recv().await.unwrap();
        if matches!(m, Msg::CrossDiff { .. }) {
            break m;
        }
    };
    let mut paths = Vec::new();
    while let Ok(path) = requests.try_recv() {
        paths.push(path);
    }
    assert!(
        paths
            .iter()
            .any(|p| p == "/apis/apps/v1/namespaces/staging/deployments/web"),
        "{paths:?}"
    );
    app.handle_msg(msg);

    assert_eq!(app.mode, Mode::Diff);
    assert_eq!(
        app.detail.lines.front().map(String::as_str),
        Some("--- test/default/web")
    );
    assert_eq!(
        app.detail.lines.get(1).map(String::as_str),
        Some("+++ test/staging/web")
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('+') && l.contains("replicas: 4")),
        "{:?}",
        app.detail.lines
    );
}

#[tokio::test]
async fn cross_context_diff_reports_missing_kind_on_target_context() {
    let (mut app, mut rx) = test_app();
    app.cluster
        .register_kind("example.io", "Widget", "widgets", true);
    app.switch_kind("widgets");
    apply(
        &mut app,
        json!({
            "apiVersion": "example.io/v1",
            "kind": "Widget",
            "metadata": {"name": "sprocket", "namespace": "default", "resourceVersion": "1"},
            "spec": {"size": "large"}
        }),
    );
    app.table_state.select(Some(0));
    app.all_contexts = vec!["staging".into()];

    // Target cluster does not have the `widgets` CRD installed.
    let remote = Arc::new(std::sync::Mutex::new(Some(Cluster::fake_with_context(
        "staging",
    ))));
    app.cross_diff_connector = Some(Arc::new(move |_| {
        let cluster = remote.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(cluster) })
    }));

    run_palette(&mut app, "diff @staging");
    let msg = loop {
        let m = rx.recv().await.unwrap();
        if matches!(m, Msg::CrossDiff { .. }) {
            break m;
        }
    };
    app.handle_msg(msg);

    assert_eq!(app.mode, Mode::Diff);
    assert!(app.flash_err);
    assert!(
        app.flash.contains("not found in context 'staging'"),
        "{}",
        app.flash
    );
}

#[tokio::test]
async fn cross_context_diff_on_helm_compares_latest_remote_release() {
    let (mut app, mut rx) = test_app();
    run_palette(&mut app, "helm");
    apply(
        &mut app,
        helm_release_with_manifest(
            "myrel",
            "default",
            2,
            2,
            "kind: ConfigMap\ndata:\n  env: dev\n",
        ),
    );
    app.table_state.select(Some(0));
    app.all_contexts = vec!["prod".into()];

    let remote_list = json!({
        "apiVersion": "v1",
        "kind": "SecretList",
        "metadata": {},
        "items": [
            helm_release_with_manifest("myrel", "default", 1, 1, "kind: ConfigMap\ndata:\n  env: old\n"),
            helm_release_with_manifest("myrel", "default", 5, 5, "kind: ConfigMap\ndata:\n  env: prod\n"),
        ]
    });
    let (remote_cluster, _requests) = mock_cluster_with_response("prod", 200, remote_list);
    let remote = Arc::new(std::sync::Mutex::new(Some(remote_cluster)));
    app.cross_diff_connector = Some(Arc::new(move |_| {
        let cluster = remote.lock().unwrap().take().unwrap();
        Box::pin(async move { Ok(cluster) })
    }));

    run_palette(&mut app, "diff @prod");
    let msg = loop {
        let m = rx.recv().await.unwrap();
        if matches!(m, Msg::CrossDiff { .. }) {
            break m;
        }
    };
    app.handle_msg(msg);

    assert_eq!(app.mode, Mode::Diff);
    assert!(!app.flash_err);
    assert!(
        app.detail
            .title
            .contains("test/default/myrel v2 → prod/default/myrel v5"),
        "{}",
        app.detail.title
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('-') && l.contains("env: dev")),
        "{:?}",
        app.detail.lines
    );
    assert!(
        app.detail
            .lines
            .iter()
            .any(|l| l.starts_with('+') && l.contains("env: prod")),
        "{:?}",
        app.detail.lines
    );
}
