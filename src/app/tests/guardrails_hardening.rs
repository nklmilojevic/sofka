use super::*;
use std::convert::Infallible;

fn type_and_enter(app: &mut App, text: &str) {
    for c in text.chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();
}

fn recording_client(app: &mut App) -> mpsc::UnboundedReceiver<(http::Method, String, Vec<u8>)> {
    let (sent, requests) = mpsc::unbounded_channel();
    app.cluster.client = kube::Client::new(
        tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let sent = sent.clone();
            async move {
                let method = req.method().clone();
                let path = req.uri().path().to_string();
                let body = req.into_body().collect_bytes().await.unwrap().to_vec();
                sent.send((method, path, body)).unwrap();
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .status(200)
                        .body(http_body_util::Full::new(hyper::body::Bytes::from(
                            json!({"apiVersion": "v1", "kind": "Status", "status": "Success"})
                                .to_string(),
                        )))
                        .unwrap(),
                )
            }
        }),
        "default",
    );
    requests
}

fn multi_container_pod_app() -> (App, Receiver<Msg>) {
    let (mut app, rx) = test_app();
    app.switch_kind("pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "api", "namespace": "default"},
            "spec": {"containers": [{"name": "app"}, {"name": "sidecar"}]}
        }),
    );
    app.table_state.select(Some(0));
    (app, rx)
}

fn deployment_app() -> (App, Receiver<Msg>) {
    let (mut app, rx) = test_app();
    app.switch_kind("deployments");
    apply(
        &mut app,
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {
                "replicas": 2,
                "template": {"spec": {"containers": [{"name": "app", "image": "nginx:1.25"}]}}
            }
        }),
    );
    app.table_state.select(Some(0));
    (app, rx)
}

fn helm_recorder(app: &mut App) -> mpsc::UnboundedReceiver<Vec<String>> {
    let (sent, ran) = mpsc::unbounded_channel::<Vec<String>>();
    app.helm_runner = std::sync::Arc::new(move |argv| {
        let sent = sent.clone();
        Box::pin(async move {
            sent.send(argv).unwrap();
            Ok(())
        })
    });
    ran
}

#[tokio::test]
async fn context_switch_cancels_pending_confirm_and_blocks_readonly_bypass() {
    let dir = std::env::temp_dir().join(format!(
        "sofka-ctx-switch-readonly-modal-{}",
        std::process::id()
    ));
    let ctx_dir = dir.join("clusters").join("test-cluster").join("prod");
    std::fs::create_dir_all(&ctx_dir).unwrap();
    std::fs::write(ctx_dir.join("config.toml"), "readonly = true\n").unwrap();

    let (mut app, _rx) = multi_container_pod_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));

    // Open a delete confirmation while on the writable context.
    app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    assert!(matches!(
        app.confirm_action,
        Some(ConfirmAction::Delete { .. })
    ));

    // Context switch to read-only prod lands before the user answers.
    let mut prod = Cluster::fake();
    prod.context = "prod".into();
    let (sent, mut requests) = mpsc::unbounded_channel();
    prod.client = kube::Client::new(
        tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let sent = sent.clone();
            async move {
                if req.method() == http::Method::DELETE {
                    sent.send((req.method().clone(), req.uri().path().to_string()))
                        .unwrap();
                }
                Ok::<_, Infallible>(
                    http::Response::builder()
                        .status(200)
                        .body(http_body_util::Full::new(hyper::body::Bytes::from(
                            json!({"apiVersion": "v1", "kind": "Status", "status": "Success"})
                                .to_string(),
                        )))
                        .unwrap(),
                )
            }
        }),
        "default",
    );
    app.apply_context_switch("prod".into(), Box::new(prod));

    assert!(app.readonly);
    assert_eq!(app.mode, Mode::Table);
    assert!(app.confirm_action.is_none());
    assert!(app.confirm_label.is_empty());

    // Pressing `y` now acts on the table, never on the discarded delete dialog.
    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    assert!(app.journal.is_empty());
    assert!(
        tokio::time::timeout(Duration::from_millis(150), requests.recv())
            .await
            .is_err()
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn context_switch_clears_all_pending_modal_states() {
    // Prompt (scale)
    {
        let (mut app, _rx) = deployment_app();
        app.handle_key(press(KeyCode::Char('s'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        assert!(app.prompt_kind.is_some());
        app.apply_context_switch("other".into(), Box::new(Cluster::fake()));
        assert_eq!(app.mode, Mode::Table);
        assert!(app.prompt_kind.is_none());
    }

    // FluxMenu (CronJob action menu)
    {
        let (mut app, _rx) = test_app();
        app.cluster
            .register_kind("batch", "CronJob", "cronjobs", true);
        app.switch_kind("cronjobs");
        apply(
            &mut app,
            json!({
                "apiVersion": "batch/v1",
                "kind": "CronJob",
                "metadata": {"name": "nightly", "namespace": "default"},
                "spec": {"jobTemplate": {"spec": {"template": {"spec": {"containers": []}}}}}
            }),
        );
        app.table_state.select(Some(0));
        app.handle_key(press(KeyCode::Char('t'))).unwrap();
        assert_eq!(app.mode, Mode::FluxMenu);
        assert!(!app.action_menu_targets.is_empty());
        app.apply_context_switch("other".into(), Box::new(Cluster::fake()));
        assert_eq!(app.mode, Mode::Table);
        assert!(app.action_menu_targets.is_empty());
        assert!(app.action_menu_objects.is_empty());
        assert!(app.action_menu_kind.is_none());
    }

    // TransferMenu
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.handle_key(press(KeyCode::Char('t'))).unwrap();
        assert_eq!(app.mode, Mode::TransferMenu);
        assert!(app.transfer_target.is_some());
        app.apply_context_switch("other".into(), Box::new(Cluster::fake()));
        assert_eq!(app.mode, Mode::Table);
        assert!(app.transfer_target.is_none());
    }

    // SetImage
    {
        let (mut app, _rx) = deployment_app();
        app.handle_key(press(KeyCode::Char('i'))).unwrap();
        assert_eq!(app.mode, Mode::SetImage);
        assert!(app.image_target.is_some());
        app.apply_context_switch("other".into(), Box::new(Cluster::fake()));
        assert_eq!(app.mode, Mode::Table);
        assert!(app.image_target.is_none());
    }

    // Containers
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.handle_key(press(KeyCode::Enter)).unwrap();
        assert_eq!(app.mode, Mode::Containers);
        assert!(app.container_pod.is_some());
        app.apply_context_switch("other".into(), Box::new(Cluster::fake()));
        assert_eq!(app.mode, Mode::Table);
        assert!(app.container_pod.is_none());
    }

    // Drain
    {
        let (mut app, _rx) = test_app();
        app.switch_kind("nodes");
        apply(
            &mut app,
            json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n1"}}),
        );
        app.table_state.select(Some(0));
        app.handle_key(press(KeyCode::Char('D'))).unwrap();
        assert_eq!(app.mode, Mode::Drain);
        assert!(!app.drain.targets.is_empty());
        app.apply_context_switch("other".into(), Box::new(Cluster::fake()));
        assert_eq!(app.mode, Mode::Table);
        assert!(app.drain.targets.is_empty());
    }

    // Dir apply preview (Mode::Diff with dir.preview) and Mode::Dir
    {
        let (mut app, _rx) = test_app();
        app.dir.preview = Some(crate::app::dir::DirPlan {
            path: std::path::PathBuf::from("deploy.yaml"),
            snapshot: r#"{"apiVersion":"v1","kind":"List","items":[]}"#.into(),
            objects: Vec::new(),
            diff: Some("+data".into()),
        });
        app.mode = Mode::Diff;
        app.apply_context_switch("other".into(), Box::new(Cluster::fake()));
        assert_eq!(app.mode, Mode::Table);
        assert!(app.dir.preview.is_none());

        app.mode = Mode::Dir;
        app.switch_context("other-2".into());
        assert_eq!(app.mode, Mode::Table);
    }

    // Starting a context switch while in Mode::Confirm also cancels immediately.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        app.switch_context("other".into());
        assert_eq!(app.mode, Mode::Table);
        assert!(app.confirm_action.is_none());
    }

    // PluginForm is cleared on context switch.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.plugin_form = Some(plugins::PluginForm::new(crate::config::Plugin {
            name: "demo".into(),
            command: "true".into(),
            ..Default::default()
        }));
        app.mode = Mode::PluginForm;
        app.apply_context_switch("other".into(), Box::new(Cluster::fake()));
        assert_eq!(app.mode, Mode::Table);
        assert!(app.plugin_form.is_none());
    }
}

#[tokio::test]
async fn stale_epoch_and_readonly_block_confirm_and_prompt_but_allow_authenticate() {
    // Stale epoch on Mode::Confirm refuses execution.
    {
        let (mut app, _rx) = multi_container_pod_app();
        let mut requests = recording_client(&mut app);
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        app.context_epoch += 1;
        app.handle_key(press(KeyCode::Char('y'))).unwrap();
        assert!(app.flash.contains("context changed"), "{}", app.flash);
        assert!(app.journal.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(150), requests.recv())
                .await
                .is_err()
        );
    }

    // Readonly enabled after Confirm opened refuses mutating ConfirmAction.
    {
        let (mut app, _rx) = multi_container_pod_app();
        let mut requests = recording_client(&mut app);
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        app.readonly = true;
        app.handle_key(press(KeyCode::Char('y'))).unwrap();
        assert!(app.flash.contains("read-only"), "{}", app.flash);
        assert!(app.journal.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(150), requests.recv())
                .await
                .is_err()
        );
    }

    // Stale epoch on GuardConfirm prompt refuses execution even on matching input.
    {
        let (mut app, _rx) = multi_container_pod_app();
        let mut requests = recording_client(&mut app);
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["delete".into()],
            confirmation: Some("type-resource-name".into()),
            ..Default::default()
        }];
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        app.context_epoch += 1;
        type_and_enter(&mut app, "api");
        assert!(app.flash.contains("context changed"), "{}", app.flash);
        assert!(app.journal.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(150), requests.recv())
                .await
                .is_err()
        );
    }

    // Stale epoch and readonly on mutating Scale prompt refuse execution.
    for flip_readonly in [false, true] {
        let (mut app, _rx) = deployment_app();
        let mut requests = recording_client(&mut app);
        app.handle_key(press(KeyCode::Char('s'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        if flip_readonly {
            app.readonly = true;
        } else {
            app.context_epoch += 1;
        }
        type_and_enter(&mut app, "5");
        let expected = if flip_readonly {
            "read-only"
        } else {
            "context changed"
        };
        assert!(app.flash.contains(expected), "{}", app.flash);
        assert!(app.journal.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(150), requests.recv())
                .await
                .is_err()
        );
    }

    // Non-mutating ConfirmAction::Authenticate still works in read-only mode.
    {
        let (mut app, _rx) = test_app();
        app.readonly = true;
        app.handle_msg(Msg::WatchError {
            generation: app.generation,
            error: "MFA code required".into(),
            failure: WatchFailure::NeedsInput,
        });
        assert_eq!(app.mode, Mode::Confirm);
        app.handle_key(press(KeyCode::Char('y'))).unwrap();
        assert!(
            matches!(app.pending, Some(Suspend::Authenticate { .. })),
            "authentication must still succeed in read-only mode"
        );
    }
}

#[tokio::test]
async fn container_picker_shell_enforces_shell_guardrails() {
    // Deny blocks shell from the container picker.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["shell".into()],
            resources: vec!["pods".into()],
            deny: true,
            reason: Some("no prod shells".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Enter)).unwrap();
        assert_eq!(app.mode, Mode::Containers);
        app.handle_key(press(KeyCode::Down)).unwrap(); // sidecar
        app.handle_key(press(KeyCode::Char('s'))).unwrap();
        assert!(app.pending.is_none());
        assert!(app.journal.is_empty());
        assert!(
            app.flash.contains("blocked by guardrail") && app.flash.contains("no prod shells"),
            "{}",
            app.flash
        );
    }

    // Plain confirm opens Mode::Confirm and preserves the chosen container.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["shell".into()],
            confirmation: Some("confirm".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Enter)).unwrap();
        app.handle_key(press(KeyCode::Down)).unwrap(); // sidecar
        app.handle_key(press(KeyCode::Char('s'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        assert!(app.pending.is_none());
        assert!(
            app.confirm_label.contains("api:sidecar"),
            "{}",
            app.confirm_label
        );
        app.handle_key(press(KeyCode::Char('y'))).unwrap();
        let Some(Suspend::Shell(argv)) = app.pending.take() else {
            panic!("expected pending shell after confirm");
        };
        let c_idx = argv.iter().position(|a| a == "-c").unwrap();
        assert_eq!(argv[c_idx + 1], "sidecar");
        assert_eq!(app.mode, Mode::Table);
    }

    // Typed confirmation rejects mismatch and launches with `-c sidecar` on match.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["shell".into()],
            confirmation: Some("type-resource-name".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Enter)).unwrap();
        app.handle_key(press(KeyCode::Down)).unwrap(); // sidecar
        app.handle_key(press(KeyCode::Char('s'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        assert!(app.pending.is_none());

        type_and_enter(&mut app, "wrong");
        assert!(app.pending.is_none());
        assert!(app.flash.contains("did not match"), "{}", app.flash);
        assert_eq!(app.mode, Mode::Table);

        app.handle_key(press(KeyCode::Enter)).unwrap();
        app.handle_key(press(KeyCode::Down)).unwrap(); // sidecar
        app.handle_key(press(KeyCode::Char('s'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_and_enter(&mut app, "api");
        let Some(Suspend::Shell(argv)) = app.pending.take() else {
            panic!("expected pending shell after typed confirmation");
        };
        let c_idx = argv.iter().position(|a| a == "-c").unwrap();
        assert_eq!(argv[c_idx + 1], "sidecar");
        assert_eq!(app.journal.len(), 1);
    }

    // Context-name typed confirmation gates container-picker shell too.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["shell".into()],
            confirmation: Some("type-context-name".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Enter)).unwrap();
        app.handle_key(press(KeyCode::Down)).unwrap(); // sidecar
        app.handle_key(press(KeyCode::Char('s'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        assert!(app.pending.is_none());
        assert!(
            app.prompt_label.contains("type 'test' to confirm"),
            "{}",
            app.prompt_label
        );

        type_and_enter(&mut app, "api");
        assert!(app.pending.is_none());
        assert!(app.flash.contains("did not match"), "{}", app.flash);

        app.handle_key(press(KeyCode::Enter)).unwrap();
        app.handle_key(press(KeyCode::Down)).unwrap(); // sidecar
        app.handle_key(press(KeyCode::Char('s'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_and_enter(&mut app, "test");
        let Some(Suspend::Shell(argv)) = app.pending.take() else {
            panic!("expected pending shell after context-name confirmation");
        };
        let c_idx = argv.iter().position(|a| a == "-c").unwrap();
        assert_eq!(argv[c_idx + 1], "sidecar");
        assert_eq!(app.journal.len(), 1);
    }
}

#[tokio::test]
async fn delete_confirm_force_toggle_enforces_force_delete_guardrails() {
    // Deny blocks toggling force on inside the delete confirm dialog.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["force-delete".into()],
            deny: true,
            reason: Some("grace period required".into()),
            ..Default::default()
        }];
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        app.handle_key(press(KeyCode::Char('f'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        assert!(
            matches!(
                app.confirm_action,
                Some(ConfirmAction::Delete { force: false, .. })
            ),
            "force must remain false when denied"
        );
        assert!(
            app.flash.contains("blocked by guardrail")
                && app.flash.contains("grace period required"),
            "{}",
            app.flash
        );
        assert!(!app.confirm_label.starts_with("Force delete"));
    }

    // max_bulk blocks toggling force on for a marked bulk delete.
    {
        let (mut app, _rx) = test_app();
        app.switch_kind("pods");
        for name in ["a", "b"] {
            apply(
                &mut app,
                json!({"apiVersion": "v1", "kind": "Pod",
                    "metadata": {"name": name, "namespace": "default"}}),
            );
        }
        app.table_state.select(Some(0));
        app.handle_key(press(KeyCode::Char(' '))).unwrap();
        app.handle_key(press(KeyCode::Down)).unwrap();
        app.handle_key(press(KeyCode::Char(' '))).unwrap();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["force-delete".into()],
            max_bulk: Some(1),
            ..Default::default()
        }];
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        app.handle_key(press(KeyCode::Char('f'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        assert!(matches!(
            app.confirm_action,
            Some(ConfirmAction::Delete { force: false, .. })
        ));
        assert!(app.flash.contains("exceeds the max"), "{}", app.flash);
    }

    // Typed confirmation escalates Mode::Confirm -> Mode::Prompt on `f`.
    {
        let (mut app, _rx) = multi_container_pod_app();
        let mut requests = recording_client(&mut app);
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["force-delete".into()],
            confirmation: Some("type-context-name".into()),
            ..Default::default()
        }];
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        app.handle_key(press(KeyCode::Char('f'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        assert!(app.confirm_action.is_none());
        assert!(
            app.prompt_label.contains("type 'test' to confirm"),
            "{}",
            app.prompt_label
        );

        // Wrong input cancels without sending a DELETE.
        type_and_enter(&mut app, "nope");
        assert!(app.flash.contains("did not match"), "{}", app.flash);
        assert!(
            tokio::time::timeout(Duration::from_millis(150), requests.recv())
                .await
                .is_err()
        );

        // Matching context name executes force delete with gracePeriodSeconds: 0.
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        app.handle_key(press(KeyCode::Char('f'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_and_enter(&mut app, "test");
        let (method, path, body) = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(method, http::Method::DELETE);
        assert_eq!(path, "/api/v1/namespaces/default/pods/api");
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["gracePeriodSeconds"], 0);
    }

    // Plain confirmation allows toggling force on in place.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["force-delete".into()],
            confirmation: Some("confirm".into()),
            ..Default::default()
        }];
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        app.handle_key(press(KeyCode::Char('f'))).unwrap();
        assert_eq!(app.mode, Mode::Confirm);
        assert!(matches!(
            app.confirm_action,
            Some(ConfirmAction::Delete { force: true, .. })
        ));
        assert!(app.confirm_label.starts_with("Force delete"));
    }
}

#[tokio::test]
async fn helm_uninstall_and_rollback_enforce_guardrails() {
    // Helm uninstall: deny, max_bulk, and typed confirmation.
    {
        let (mut app, _rx) = test_app();
        let mut ran = helm_recorder(&mut app);
        app.open_helm_releases();
        for name in ["myapp", "other"] {
            apply(
                &mut app,
                helm_release_secret(name, "default", 1, "deployed"),
            );
        }
        app.table_state.select(Some(0));

        // Deny
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["delete".into()],
            resources: vec!["helm".into()],
            deny: true,
            reason: Some("no helm uninstall".into()),
            ..Default::default()
        }];
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Table);
        assert!(
            app.flash.contains("blocked by guardrail") && app.flash.contains("no helm uninstall"),
            "{}",
            app.flash
        );
        assert!(ran.try_recv().is_err());

        // max_bulk
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["delete".into()],
            resources: vec!["helm".into()],
            max_bulk: Some(1),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Char(' '))).unwrap();
        app.handle_key(press(KeyCode::Down)).unwrap();
        app.handle_key(press(KeyCode::Char(' '))).unwrap();
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Table);
        assert!(app.flash.contains("exceeds the max"), "{}", app.flash);
        assert!(ran.try_recv().is_err());

        // Typed confirmation on a single release
        app.clear_marks();
        app.table_state.select(Some(0));
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["delete".into()],
            resources: vec!["helm".into()],
            confirmation: Some("type-resource-name".into()),
            ..Default::default()
        }];
        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_and_enter(&mut app, "wrong");
        assert!(ran.try_recv().is_err());

        app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_and_enter(&mut app, "myapp");
        let argv = tokio::time::timeout(Duration::from_secs(2), ran.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(argv.contains(&"uninstall".to_string()) && argv.contains(&"myapp".to_string()));
    }

    // Helm rollback: deny and typed confirmation.
    {
        let (mut app, _rx) = test_app();
        let mut ran = helm_recorder(&mut app);
        app.open_helm_releases();
        apply(
            &mut app,
            helm_release_secret("myapp", "default", 2, "deployed"),
        );
        app.table_state.select(Some(0));
        app.handle_key(press(KeyCode::Enter)).unwrap();
        apply(
            &mut app,
            helm_release_secret("myapp", "default", 1, "superseded"),
        );
        apply(
            &mut app,
            helm_release_secret("myapp", "default", 2, "deployed"),
        );
        let old_idx = app
            .rows()
            .iter()
            .position(|o| crate::helm::revision(o) == Some(1))
            .unwrap();
        app.table_state.select(Some(old_idx));

        // Deny
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["rollback".into()],
            resources: vec!["helm".into()],
            deny: true,
            reason: Some("rollback via gitops".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Char('r'))).unwrap();
        assert_eq!(app.mode, Mode::Table);
        assert!(
            app.flash.contains("blocked by guardrail") && app.flash.contains("rollback via gitops"),
            "{}",
            app.flash
        );
        assert!(ran.try_recv().is_err());

        // Typed confirmation
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["rollback".into()],
            resources: vec!["helm".into()],
            confirmation: Some("type-context-name".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Char('r'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_and_enter(&mut app, "wrong");
        assert!(ran.try_recv().is_err());

        app.handle_key(press(KeyCode::Char('r'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_and_enter(&mut app, "test");
        let argv = tokio::time::timeout(Duration::from_secs(2), ran.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(argv.contains(&"rollback".to_string()) && argv.contains(&"1".to_string()));
    }
}

#[tokio::test]
async fn attach_enforces_shell_guardrails_and_records_journal() {
    // Unguarded attach queues kubectl attach and records in the journal.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.handle_key(press(KeyCode::Char('a'))).unwrap();
        let Some(Suspend::Shell(argv)) = app.pending.take() else {
            panic!("expected pending attach shell");
        };
        assert!(argv.contains(&"attach".to_string()), "{argv:?}");
        assert!(argv.contains(&"api".to_string()), "{argv:?}");
        assert_eq!(app.journal.len(), 1);
        let lines = app.journal.lines().join("\n");
        assert!(
            lines.contains("attach") && lines.contains("api in default"),
            "{lines}"
        );
    }

    // Deny blocks attach and does not write to the journal.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["shell".into()],
            deny: true,
            reason: Some("no attach".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Char('a'))).unwrap();
        assert!(app.pending.is_none());
        assert!(app.journal.is_empty());
        assert!(
            app.flash.contains("blocked by guardrail") && app.flash.contains("no attach"),
            "{}",
            app.flash
        );
    }

    // Typed confirmation gates attach and records in the journal only after match.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["shell".into()],
            confirmation: Some("type-resource-name".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Char('a'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        assert!(app.pending.is_none());
        assert!(app.journal.is_empty());

        type_and_enter(&mut app, "wrong");
        assert!(app.pending.is_none());
        assert!(app.journal.is_empty());

        app.handle_key(press(KeyCode::Char('a'))).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_and_enter(&mut app, "api");
        let Some(Suspend::Shell(argv)) = app.pending.take() else {
            panic!("expected pending attach after typed confirmation");
        };
        assert!(argv.contains(&"attach".to_string()), "{argv:?}");
        assert_eq!(app.journal.len(), 1);
    }
}

#[tokio::test]
async fn edit_enforces_guardrails_and_warns_for_argocd_managed_resources() {
    // Guardrail `edit` deny blocks `e` from the table.
    {
        let (mut app, _rx) = multi_container_pod_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["edit".into()],
            deny: true,
            reason: Some("use gitops".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Char('e'))).unwrap();
        assert!(app.pending.is_none());
        assert!(app.journal.is_empty());
        assert!(
            app.flash.contains("blocked by guardrail") && app.flash.contains("use gitops"),
            "{}",
            app.flash
        );
    }

    // Guardrail `secret-edit` also blocks raw `kubectl edit` (`e`) on secrets
    // in the table and escalates `e` in YAML view over the document.
    {
        let (mut app, _rx) = test_app();
        app.switch_kind("secrets");
        apply(
            &mut app,
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {"name": "creds", "namespace": "default"},
                "data": {"token": "c2VjcmV0"}
            }),
        );
        app.table_state.select(Some(0));
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["secret-edit".into()],
            resources: vec!["secrets".into()],
            deny: true,
            reason: Some("secrets are sealed".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Char('e'))).unwrap();
        assert!(app.pending.is_none());
        assert!(
            app.flash.contains("blocked by guardrail") && app.flash.contains("secrets are sealed"),
            "{}",
            app.flash
        );

        // Escalate to typed confirmation when editing from YAML view.
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["secret-edit".into()],
            resources: vec!["secrets".into()],
            confirmation: Some("type-resource-name".into()),
            ..Default::default()
        }];
        app.handle_key(press(KeyCode::Char('y'))).unwrap();
        assert_eq!(app.mode, Mode::Detail);
        press_document_edit(&mut app);
        let path = std::path::PathBuf::from(edit_argv(&mut app).last().unwrap());
        let edited = touch_yaml_label(&path, "env", "prod");
        close_yaml_editor(&mut app, &path, &edited);
        assert_eq!(app.mode, Mode::Prompt);
        assert!(app.prompt_over_document());
        assert!(app.pending.is_none());
        // Secret values must never leak into the confirmation prompt.
        assert!(
            !app.prompt_label.contains("c2VjcmV0"),
            "{}",
            app.prompt_label
        );

        let mut requests = recording_client(&mut app);
        type_and_enter(&mut app, "creds");
        assert_eq!(app.mode, Mode::Detail);
        let (method, req_path, _) = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(method, http::Method::PUT);
        assert_eq!(req_path, "/api/v1/namespaces/default/secrets/creds");
    }

    // Argo CD-managed object warns on `e`, and carries the warning into a typed
    // confirmation prompt when a guardrail escalates it.
    {
        let (mut app, _rx) = test_app();
        app.switch_kind("deployments");
        apply(
            &mut app,
            json!({
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                    "name": "web",
                    "namespace": "default",
                    "annotations": {
                        "argocd.argoproj.io/tracking-id": "guestbook:apps/Deployment:default/web"
                    }
                }
            }),
        );
        app.table_state.select(Some(0));

        let path = open_table_yaml_editor(&mut app);
        let edited = touch_yaml_label(&path, "env", "prod");
        close_yaml_editor(&mut app, &path, &edited);
        assert_eq!(app.mode, Mode::Confirm);
        assert!(app.pending.is_none());
        assert!(
            app.confirm_label
                .contains("Managed by Argo CD Application guestbook")
                && app.confirm_label.contains("reverted"),
            "{}",
            app.confirm_label
        );
        app.handle_key(press(KeyCode::Char('y'))).unwrap();
        assert_eq!(app.journal.len(), 1);

        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["edit".into()],
            confirmation: Some("type-resource-name".into()),
            ..Default::default()
        }];
        let path = open_table_yaml_editor(&mut app);
        let edited = touch_yaml_label(&path, "env", "staging");
        close_yaml_editor(&mut app, &path, &edited);
        assert_eq!(app.mode, Mode::Prompt);
        assert!(
            app.prompt_label
                .contains("Managed by Argo CD Application guestbook")
                && app.prompt_label.contains("type 'web' to confirm"),
            "{}",
            app.prompt_label
        );
    }
}

#[tokio::test]
async fn decoded_secret_edit_enforces_edit_guardrails() {
    // `actions = ["edit"]` with `deny = true` must block `x` -> `e` before
    // opening the temp editor file.
    {
        let (mut app, _rx) = decoded_secret_app();
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["edit".into()],
            deny: true,
            reason: Some("no edits in prod".into()),
            ..Default::default()
        }];
        press_document_edit(&mut app);
        assert!(app.pending.is_none());
        assert!(app.secret_edit.is_none());
        assert!(
            app.flash.contains("blocked by guardrail") && app.flash.contains("no edits in prod"),
            "{}",
            app.flash
        );
    }

    // `actions = ["edit"]` with `type-context-name` must escalate saving the
    // decoded secret edit to a context-name confirmation prompt.
    {
        let (mut app, _rx) = decoded_secret_app();
        let mut requests = recording_client(&mut app);
        app.guardrails = vec![crate::config::Guardrail {
            actions: vec!["edit".into()],
            confirmation: Some("type-context-name".into()),
            ..Default::default()
        }];
        let path = open_secret_editor(&mut app);
        close_secret_editor(
            &mut app,
            &path,
            "stringData:\n  token: rotated\n  cert: |\n    a\n    b\n",
        );
        assert_eq!(app.mode, Mode::Prompt);
        assert!(app.prompt_over_document());
        assert!(
            app.prompt_label.contains("type 'test' to confirm"),
            "{}",
            app.prompt_label
        );

        // Wrong confirmation cancels without patching the Secret.
        type_and_enter(&mut app, "creds");
        assert_eq!(app.mode, Mode::Detail);
        assert!(app.flash.contains("did not match"), "{}", app.flash);
        assert!(app.journal.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(150), requests.recv())
                .await
                .is_err()
        );

        // Matching context name applies the Secret patch.
        let path = open_secret_editor(&mut app);
        close_secret_editor(
            &mut app,
            &path,
            "stringData:\n  token: rotated\n  cert: |\n    a\n    b\n",
        );
        assert_eq!(app.mode, Mode::Prompt);
        type_and_enter(&mut app, "test");
        let (method, req_path, _) = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(method, http::Method::PATCH);
        assert_eq!(req_path, "/api/v1/namespaces/default/secrets/creds");
        assert_eq!(app.journal.len(), 1);
    }
}
