use super::*;
use crate::pvcexplore::Mount;
use http_body_util::BodyExt;

fn recording_client(
    handler: impl Fn(String, String, Value) -> (u16, Value) + Send + Sync + 'static,
) -> kube::Client {
    let handler = Arc::new(handler);
    kube::Client::new(
        tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let handler = Arc::clone(&handler);
            async move {
                let method = request.method().to_string();
                let path = request.uri().path().to_string();
                let body = request.into_body().collect().await.unwrap().to_bytes();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (code, resp) = handler(method, path, body);
                let bytes = serde_json::to_vec(&resp).unwrap();
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(code)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(bytes))
                        .unwrap(),
                )
            }
        }),
        "default",
    )
}

fn run_palette(app: &mut App, cmd: &str) {
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    for c in cmd.chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();
}

async fn wait_for_delete(deletes: &Arc<std::sync::Mutex<Vec<String>>>, expected: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while deletes.lock().unwrap().len() < expected {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for helper pod DELETE");
}

#[test]
fn mode_is_overlay_exhaustive_classification() {
    let all_modes = [
        Mode::Table,
        Mode::Command,
        Mode::Filter,
        Mode::Detail,
        Mode::Logs,
        Mode::LogFilter,
        Mode::DocFilter,
        Mode::Help,
        Mode::Namespaces,
        Mode::Contexts,
        Mode::SortPicker,
        Mode::CopyPicker,
        Mode::Containers,
        Mode::SetImage,
        Mode::Drain,
        Mode::Confirm,
        Mode::Prompt,
        Mode::Pulse,
        Mode::Xray,
        Mode::Rbac,
        Mode::Explain,
        Mode::Timeline,
        Mode::Gitops,
        Mode::Argocd,
        Mode::Adjacent,
        Mode::Diff,
        Mode::Events,
        Mode::FluxMenu,
        Mode::TransferMenu,
        Mode::PortForwards,
        Mode::Skins,
        Mode::Snapshots,
        Mode::Fleet,
        Mode::Find,
        Mode::PvcExplore,
        Mode::Dir,
        Mode::PortForwardPicker,
        Mode::PluginForm,
    ];

    let mut overlay_count = 0usize;
    let mut host_count = 0usize;
    for mode in all_modes {
        let expected = match mode {
            Mode::Command
            | Mode::Help
            | Mode::Filter
            | Mode::DocFilter
            | Mode::LogFilter
            | Mode::Confirm
            | Mode::Prompt
            | Mode::PluginForm
            | Mode::SortPicker
            | Mode::CopyPicker => true,
            Mode::Table
            | Mode::Detail
            | Mode::Logs
            | Mode::Diff
            | Mode::Events
            | Mode::Namespaces
            | Mode::Contexts
            | Mode::Containers
            | Mode::SetImage
            | Mode::Drain
            | Mode::Pulse
            | Mode::Xray
            | Mode::Rbac
            | Mode::Explain
            | Mode::Timeline
            | Mode::Gitops
            | Mode::Argocd
            | Mode::Adjacent
            | Mode::FluxMenu
            | Mode::TransferMenu
            | Mode::PortForwards
            | Mode::Skins
            | Mode::Snapshots
            | Mode::Fleet
            | Mode::Find
            | Mode::PvcExplore
            | Mode::Dir
            | Mode::PortForwardPicker => false,
        };
        assert_eq!(mode.is_overlay(), expected, "mode={mode:?}");
        if expected {
            overlay_count += 1;
        } else {
            host_count += 1;
        }
    }
    assert_eq!(overlay_count, 10);
    assert_eq!(host_count, 28);
}

#[tokio::test]
async fn pvc_explore_help_search_preserves_helper_pod_across_messages_and_tears_down_on_exit() {
    let deletes = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes_log = Arc::clone(&deletes);
    let (mut app, _rx) = app_with_pvc("Bound");
    app.cluster.client = recording_client(move |method, path, _body| {
        if method == "DELETE" {
            deletes_log.lock().unwrap().push(path);
        }
        (
            200,
            json!({
                "apiVersion": "v1",
                "kind": "Status",
                "status": "Success",
                "code": 200
            }),
        )
    });

    // Enter PvcExplore backed by a tracked helper pod.
    app.handle_key(press(KeyCode::Char('x'))).unwrap();
    resolve_pvc(
        &mut app,
        Ok(Some(Mount {
            pod: "sofka-pvc-keep".into(),
            container: "explore".into(),
            path: "/pvc".into(),
            sub_path: Some(String::new()),
            read_only: false,
            helper: true,
        })),
    );
    assert_eq!(app.mode, Mode::PvcExplore);
    assert!(app.pvc.active);

    // PvcExplore -> ? (Help) -> / (DocFilter): nested overlays must keep the
    // PVC browser session and helper pod alive, including when watch messages
    // arrive via handle_msg().
    app.handle_key(press(KeyCode::Char('?'))).unwrap();
    assert_eq!(app.mode, Mode::Help);
    assert!(app.pvc.active);

    app.handle_key(press(KeyCode::Char('/'))).unwrap();
    assert_eq!(app.mode, Mode::DocFilter);
    app.handle_key(press(KeyCode::Char('p'))).unwrap();
    app.handle_key(press(KeyCode::Char('v'))).unwrap();
    app.handle_key(press(KeyCode::Char('c'))).unwrap();
    assert!(app.pvc.active);

    // Previously, lifecycle.rs's diverging overlay list omitted Mode::DocFilter
    // and tore down the helper pod as soon as any Msg landed.
    app.handle_msg(Msg::Synced {
        generation: app.generation,
    });
    tokio::task::yield_now().await;
    assert!(app.pvc.active, "handle_msg must not tear down PvcExplore");
    assert!(
        deletes.lock().unwrap().is_empty(),
        "helper pod must not be deleted while searching help: {:?}",
        deletes.lock().unwrap()
    );

    // Esc out of DocFilter -> Help, then Esc out of Help -> PvcExplore.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Help);
    app.handle_msg(Msg::Synced {
        generation: app.generation,
    });
    assert!(app.pvc.active);
    assert!(deletes.lock().unwrap().is_empty());

    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::PvcExplore);
    assert!(app.pvc.active);
    assert!(deletes.lock().unwrap().is_empty());

    // Leaving PvcExplore via Esc tears down the helper pod cleanly.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);
    assert!(!app.pvc.active);
    wait_for_delete(&deletes, 1).await;
    assert_eq!(
        deletes.lock().unwrap().as_slice(),
        ["/api/v1/namespaces/default/pods/sofka-pvc-keep"]
    );
}

#[tokio::test]
async fn pvc_explore_palette_exit_tears_down_helper_respecting_active_transfer_refcount() {
    let deletes = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes_log = Arc::clone(&deletes);
    let (mut app, _rx) = app_with_pvc("Bound");
    app.cluster.client = recording_client(move |method, path, _body| {
        if method == "DELETE" {
            deletes_log.lock().unwrap().push(path);
        }
        (
            200,
            json!({
                "apiVersion": "v1",
                "kind": "Status",
                "status": "Success",
                "code": 200
            }),
        )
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
    assert_eq!(app.mode, Mode::PvcExplore);

    // Pin helper pod with an active transfer claim, then navigate away via `:pods`.
    let claim = app.claim_status("copying file…");
    app.acquire_pvc_helper_transfer("default", "sofka-pvc-busy", claim);

    run_palette(&mut app, "pods");
    assert_eq!(app.mode, Mode::Table);
    assert!(!app.pvc.active);
    tokio::task::yield_now().await;
    assert!(
        deletes.lock().unwrap().is_empty(),
        "helper pod must not be deleted while an active transfer holds a ref"
    );

    // Releasing the transfer triggers the deferred DELETE.
    app.release_pvc_helper_transfer(claim);
    wait_for_delete(&deletes, 1).await;
    assert_eq!(
        deletes.lock().unwrap().as_slice(),
        ["/api/v1/namespaces/default/pods/sofka-pvc-busy"]
    );
}

#[tokio::test]
async fn abandoning_confirm_via_palette_clears_all_confirm_fields() {
    let (mut app, _rx) = app_with_pod();
    app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    assert!(app.confirm_action.is_some());
    assert!(!app.confirm_label.is_empty());
    app.confirm_note = "\nExtra warning note".into();
    app.confirm_return = Mode::Detail;

    // Opening `:` and backing out with Esc keeps the pending Confirm intact.
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    assert_eq!(app.mode, Mode::Command);
    assert!(app.confirm_action.is_some());
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    assert!(app.confirm_action.is_some());
    assert!(!app.confirm_label.is_empty());
    assert_eq!(app.confirm_note, "\nExtra warning note");
    assert_eq!(app.confirm_return, Mode::Detail);

    // Visiting Help and searching inside Help over Confirm also keeps it intact,
    // even when async messages arrive.
    app.handle_key(press(KeyCode::Char('?'))).unwrap();
    app.handle_key(press(KeyCode::Char('/'))).unwrap();
    app.handle_msg(Msg::Synced {
        generation: app.generation,
    });
    app.handle_key(press(KeyCode::Esc)).unwrap();
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    assert!(app.confirm_action.is_some());

    // Navigating away via `:pods` cleanly tears down ConfirmAction and all
    // confirm dialog fields.
    run_palette(&mut app, "pods");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.confirm_action.is_none());
    assert!(app.confirm_label.is_empty());
    assert!(app.confirm_note.is_empty());
    assert_eq!(app.confirm_return, Mode::Table);
    assert_eq!(app.confirm_epoch, app.context_epoch);
}

#[tokio::test]
async fn abandoning_confirm_through_help_and_palette_clears_all_confirm_fields() {
    let (mut app, _rx) = app_with_pod();
    app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    app.confirm_note = "\nStacked confirm note".into();
    app.confirm_return = Mode::Contexts;

    // Confirm -> ? (Help) -> :pods -> Enter must unwind through Help and tear
    // down the abandoned Confirm dialog.
    app.handle_key(press(KeyCode::Char('?'))).unwrap();
    assert_eq!(app.mode, Mode::Help);
    run_palette(&mut app, "pods");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.confirm_action.is_none());
    assert!(app.confirm_label.is_empty());
    assert!(app.confirm_note.is_empty());
    assert_eq!(app.confirm_return, Mode::Table);
    assert_eq!(app.confirm_epoch, app.context_epoch);
}

#[tokio::test]
async fn abandoning_confirm_via_palette_for_another_confirm_replaces_without_leaking_state() {
    let deletes = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes_log = Arc::clone(&deletes);
    let (mut app, _rx) = app_with_pvc("Bound");
    app.cluster.client = recording_client(move |method, path, _body| {
        if method == "DELETE" {
            deletes_log.lock().unwrap().push(path);
        }
        (
            200,
            json!({
                "apiVersion": "v1",
                "kind": "Status",
                "status": "Success",
                "code": 200
            }),
        )
    });
    app.launched_node_debuggers.push(LaunchedNodeDebugger {
        namespace: "default".into(),
        node: "node-a".into(),
        container: "debugger-1".into(),
    });
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["shell".into()],
        confirmation: Some("confirm".into()),
        ..Default::default()
    }];
    app.handle_key(press(KeyCode::Char('s'))).unwrap();
    resolve_pvc(
        &mut app,
        Ok(Some(Mount {
            pod: "sofka-pvc-abandoned".into(),
            container: "explore".into(),
            path: "/pvc".into(),
            sub_path: Some(String::new()),
            read_only: false,
            helper: true,
        })),
    );
    assert_eq!(app.mode, Mode::Confirm);
    app.confirm_note = "\nStale note from previous confirm".into();

    // `:` then Esc keeps the PvcShell confirm and its helper pod alive.
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    assert_eq!(app.mode, Mode::Command);
    assert!(app.pvc.shell_pending);
    assert!(app.pvc.mount.is_some());
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    assert!(app.pvc.shell_pending);
    assert!(app.pvc.mount.is_some());
    assert!(deletes.lock().unwrap().is_empty());

    // Running `:debug-clean` from the palette abandons the PvcShell confirm
    // (releasing its helper pod and clearing confirm_note) before arming the
    // new CleanupDebuggers confirm.
    run_palette(&mut app, "debug-clean");
    assert_eq!(app.mode, Mode::Confirm);
    assert!(matches!(
        app.confirm_action,
        Some(ConfirmAction::CleanupDebuggers)
    ));
    assert!(!app.pvc.shell_pending);
    assert!(app.pvc.mount.is_none());
    assert!(app.confirm_note.is_empty());
    wait_for_delete(&deletes, 1).await;
    assert_eq!(
        deletes.lock().unwrap().as_slice(),
        ["/api/v1/namespaces/default/pods/sofka-pvc-abandoned"]
    );
}

#[tokio::test]
async fn pvc_recovery_offer_while_help_open_preserves_browser_and_sets_pvc_return() {
    let deletes = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes_log = Arc::clone(&deletes);
    let (mut app, _rx) = app_with_pvc("Bound");
    app.cluster.client = recording_client(move |method, path, _body| {
        if method == "DELETE" {
            deletes_log.lock().unwrap().push(path);
        }
        (
            200,
            json!({
                "apiVersion": "v1",
                "kind": "Status",
                "status": "Success",
                "code": 200
            }),
        )
    });

    app.handle_key(press(KeyCode::Char('x'))).unwrap();
    resolve_pvc(
        &mut app,
        Ok(Some(Mount {
            pod: "sofka-pvc-live".into(),
            container: "explore".into(),
            path: "/pvc".into(),
            sub_path: Some(String::new()),
            read_only: false,
            helper: true,
        })),
    );
    assert_eq!(app.mode, Mode::PvcExplore);
    assert!(app.pvc.active);

    // Open Help over PvcExplore, then deliver an async resolve returning None
    // (offering a helper pod). `begin_guarded` must resolve the host through
    // Help so `confirm_return` stays `Mode::PvcExplore` and the active browser
    // is not torn down.
    app.handle_key(press(KeyCode::Char('?'))).unwrap();
    assert_eq!(app.mode, Mode::Help);
    let claim = app.claim_status("resolving…");
    app.handle_msg(Msg::PvcTarget {
        generation: app.generation,
        run: app.pvc.run,
        namespace: "default".into(),
        context: app.cluster.context.clone(),
        claim,
        result: Ok(None),
    });

    assert_eq!(app.mode, Mode::Confirm);
    assert!(matches!(
        app.confirm_action,
        Some(ConfirmAction::PvcHelper { .. })
    ));
    assert_eq!(app.confirm_return, Mode::PvcExplore);
    assert!(app.pvc.active);
    tokio::task::yield_now().await;
    assert!(deletes.lock().unwrap().is_empty());

    // Dismissing the helper offer returns cleanly to PvcExplore.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::PvcExplore);
    assert!(app.pvc.active);
    assert!(app.confirm_action.is_none());
    assert!(deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn guardrail_prompt_over_pvc_explore_survives_messages_and_cleans_up_on_esc() {
    let deletes = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes_log = Arc::clone(&deletes);
    let (mut app, _rx) = app_with_pvc("Bound");
    app.cluster.client = recording_client(move |method, path, _body| {
        if method == "DELETE" {
            deletes_log.lock().unwrap().push(path);
        }
        (
            200,
            json!({
                "apiVersion": "v1",
                "kind": "Status",
                "status": "Success",
                "code": 200
            }),
        )
    });
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["shell".into()],
        confirmation: Some("type-resource-name".into()),
        ..Default::default()
    }];

    app.handle_key(press(KeyCode::Char('x'))).unwrap();
    resolve_pvc(
        &mut app,
        Ok(Some(Mount {
            pod: "sofka-pvc-prompt".into(),
            container: "explore".into(),
            path: "/pvc".into(),
            sub_path: Some(String::new()),
            read_only: false,
            helper: true,
        })),
    );
    assert_eq!(app.mode, Mode::PvcExplore);

    // Pressing `s` inside PvcExplore triggers a typed guardrail Prompt with
    // `confirm_return == Mode::PvcExplore`.
    app.handle_key(press(KeyCode::Char('s'))).unwrap();
    assert_eq!(app.mode, Mode::Prompt);
    assert_eq!(app.confirm_return, Mode::PvcExplore);
    assert!(matches!(
        app.prompt_kind,
        Some(PromptKind::GuardConfirm { .. })
    ));

    // Async watch messages must keep the prompt and PVC browser intact.
    app.handle_msg(Msg::Synced {
        generation: app.generation,
    });
    tokio::task::yield_now().await;
    assert_eq!(app.mode, Mode::Prompt);
    assert_eq!(app.confirm_return, Mode::PvcExplore);
    assert!(app.prompt_kind.is_some());
    assert!(app.pvc.active);
    assert!(deletes.lock().unwrap().is_empty());

    // Esc returns to PvcExplore and clears all prompt/confirm fields without
    // tearing down the browser helper pod.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::PvcExplore);
    assert!(app.pvc.active);
    assert!(app.prompt_kind.is_none());
    assert!(app.prompt_label.is_empty());
    assert!(app.prompt_input.is_empty());
    assert_eq!(app.confirm_return, Mode::Table);
    assert!(deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn arm_confirm_and_arm_prompt_release_replaced_pvc_shell_and_note() {
    let deletes = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let deletes_log = Arc::clone(&deletes);
    let (mut app, _rx) = app_with_pvc("Bound");
    app.cluster.client = recording_client(move |method, path, _body| {
        if method == "DELETE" {
            deletes_log.lock().unwrap().push(path);
        }
        (
            200,
            json!({
                "apiVersion": "v1",
                "kind": "Status",
                "status": "Success",
                "code": 200
            }),
        )
    });

    // Replace an armed PvcShell ConfirmAction directly via `arm_confirm`.
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["shell".into()],
        confirmation: Some("confirm".into()),
        ..Default::default()
    }];
    app.handle_key(press(KeyCode::Char('s'))).unwrap();
    resolve_pvc(
        &mut app,
        Ok(Some(Mount {
            pod: "sofka-pvc-replaced-confirm".into(),
            container: "explore".into(),
            path: "/pvc".into(),
            sub_path: Some(String::new()),
            read_only: false,
            helper: true,
        })),
    );
    app.confirm_note = "\nstale note".into();
    app.arm_confirm(ConfirmAction::CleanupDebuggers);
    assert!(app.confirm_note.is_empty());
    assert!(!app.pvc.shell_pending);
    assert!(app.pvc.mount.is_none());
    wait_for_delete(&deletes, 1).await;
    assert_eq!(
        deletes.lock().unwrap().as_slice(),
        ["/api/v1/namespaces/default/pods/sofka-pvc-replaced-confirm"]
    );

    // Replace an armed PvcShell GuardConfirm prompt directly via `arm_prompt`.
    app.guardrails = vec![crate::config::Guardrail {
        actions: vec!["shell".into()],
        confirmation: Some("type-resource-name".into()),
        ..Default::default()
    }];
    app.mode = Mode::Table;
    app.handle_key(press(KeyCode::Char('s'))).unwrap();
    resolve_pvc(
        &mut app,
        Ok(Some(Mount {
            pod: "sofka-pvc-replaced-prompt".into(),
            container: "explore".into(),
            path: "/pvc".into(),
            sub_path: Some(String::new()),
            read_only: false,
            helper: true,
        })),
    );
    assert_eq!(app.mode, Mode::Prompt);
    app.arm_prompt(PromptKind::LogLookback);
    assert!(!app.pvc.shell_pending);
    assert!(app.pvc.mount.is_none());
    wait_for_delete(&deletes, 2).await;
    assert_eq!(
        deletes.lock().unwrap().as_slice(),
        [
            "/api/v1/namespaces/default/pods/sofka-pvc-replaced-confirm",
            "/api/v1/namespaces/default/pods/sofka-pvc-replaced-prompt",
        ]
    );
}

#[tokio::test]
async fn detail_palette_jump_to_table_rooted_confirm_clears_document_source() {
    let (mut app, _rx) = app_with_pod();
    app.launched_node_debuggers.push(LaunchedNodeDebugger {
        namespace: "default".into(),
        node: "node-a".into(),
        container: "debugger-1".into(),
    });

    app.handle_key(press(KeyCode::Char('y'))).unwrap();
    assert_eq!(app.mode, Mode::Detail);
    assert!(app.document_source.is_some());

    // Visiting `:` and pressing Esc keeps the document source intact.
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    assert_eq!(app.mode, Mode::Command);
    assert!(app.document_source.is_some());
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Detail);
    assert!(app.document_source.is_some());

    // Jumping from Detail to a Table-rooted Confirm (`:debug-clean`) leaves
    // Detail and must clear `document_source` immediately.
    run_palette(&mut app, "debug-clean");
    assert_eq!(app.mode, Mode::Confirm);
    assert!(matches!(
        app.confirm_action,
        Some(ConfirmAction::CleanupDebuggers)
    ));
    assert!(app.document_source.is_none());
}

#[tokio::test]
async fn drain_confirm_under_palette_keeps_drain_host_and_help_keys_do_not_scroll_drain() {
    let (mut app, _rx) = test_app();
    app.switch_kind("nodes");
    apply(
        &mut app,
        json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "node-a"}}),
    );
    app.table_state.select(Some(0));

    app.handle_key(press(KeyCode::Char('D'))).unwrap();
    assert_eq!(app.mode, Mode::Drain);
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    assert!(app.drain_confirmation());

    // Opening `:` over drain confirm keeps `drain_confirmation()` true and
    // resolves `overlay_host_mode()` back to `Mode::Drain`.
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    assert_eq!(app.mode, Mode::Command);
    assert!(app.drain_confirmation());
    assert_eq!(app.overlay_host_mode(), Mode::Drain);
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Confirm);

    // Opening `?` over drain confirm also keeps `Mode::Drain` as the host, but
    // PageDown in Help must not be hijacked to scroll `app.drain.scroll`.
    app.handle_key(press(KeyCode::Char('?'))).unwrap();
    assert_eq!(app.mode, Mode::Help);
    assert_eq!(app.overlay_host_mode(), Mode::Drain);
    let scroll_before = app.drain.scroll;
    app.handle_key(press(KeyCode::PageDown)).unwrap();
    assert_eq!(app.drain.scroll, scroll_before);

    // Esc -> Confirm -> Esc -> Drain.
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Confirm);
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Drain);
}

#[tokio::test]
async fn cyclic_overlay_return_pointers_terminate_cleanly() {
    let (mut app, _rx) = test_app();
    app.mode = Mode::Command;
    app.palette_return = Mode::Help;
    app.help_return = Mode::Command;

    assert!(app.mode_or_under_overlay(Mode::Command));
    assert!(app.mode_or_under_overlay(Mode::Help));
    assert!(!app.mode_or_under_overlay(Mode::Table));
    assert!(matches!(
        app.overlay_host_mode(),
        Mode::Command | Mode::Help
    ));
}
