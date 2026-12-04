use super::*;
use crate::config::{PreviewLayout, PreviewMode};
use crate::store::{EventLine, PreviewContent};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn pod_json(name: &str, rv: &str, phase: &str, uid: &str) -> serde_json::Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": name,
            "namespace": "default",
            "uid": uid,
            "resourceVersion": rv,
            "managedFields": [{"manager": "kubectl", "operation": "Update"}]
        },
        "spec": {
            "containers": [
                {"name": "app", "image": format!("nginx:{rv}")},
                {"name": "sidecar", "image": "busybox:1.36"}
            ],
            "restartPolicy": "Always",
            "serviceAccountName": "default"
        },
        "status": {
            "phase": phase
        }
    })
}

fn alt(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

#[tokio::test]
async fn preview_toggle_yaml_follow_scroll_and_cycle_via_handle_key() {
    let (mut app, _rx) = test_app();
    app.switch_kind("pods");
    apply(&mut app, pod_json("alpha", "10", "Running", "uid-alpha"));
    apply(&mut app, pod_json("beta", "20", "Pending", "uid-beta"));

    assert!(!app.preview.enabled);

    // `alt-p` toggles preview on and renders YAML immediately without managedFields.
    app.handle_key(alt(KeyCode::Char('p'))).unwrap();
    assert!(app.preview.enabled);
    assert_eq!(app.preview.mode, PreviewMode::Yaml);
    assert_eq!(app.preview.target_name, "alpha");
    let yaml_a: String = app
        .preview
        .doc
        .lines
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(yaml_a.contains("name: alpha"), "{yaml_a}");
    assert!(yaml_a.contains("nginx:10"), "{yaml_a}");
    assert!(
        !yaml_a.contains("managedFields"),
        "managedFields should be stripped from preview YAML:\n{yaml_a}"
    );

    // Scroll the preview pane down without moving the table cursor.
    let selected_before = app.table_state.selected();
    app.handle_key(alt(KeyCode::Down)).unwrap();
    assert_eq!(app.table_state.selected(), selected_before);
    assert_eq!(app.preview.doc.scroll, 3);

    // A watch update for the SAME object updates YAML live and preserves scroll.
    apply(&mut app, pod_json("alpha", "11", "Running", "uid-alpha"));
    let yaml_a2: String = app
        .preview
        .doc
        .lines
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(yaml_a2.contains("nginx:11"), "{yaml_a2}");
    assert_eq!(
        app.preview.doc.scroll, 3,
        "scroll must stay put when the same object updates"
    );

    // Scroll back up with alt-up.
    app.handle_key(alt(KeyCode::Up)).unwrap();
    assert_eq!(app.preview.doc.scroll, 0);

    // Moving the table cursor updates YAML immediately and resets scroll to 0.
    app.handle_key(alt(KeyCode::Down)).unwrap();
    assert!(app.preview.doc.scroll > 0);
    app.handle_key(press(KeyCode::Char('j'))).unwrap();
    assert_eq!(app.preview.target_name, "beta");
    assert_eq!(app.preview.doc.scroll, 0);
    let yaml_b: String = app
        .preview
        .doc
        .lines
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(yaml_b.contains("name: beta"), "{yaml_b}");
    assert!(yaml_b.contains("Pending"), "{yaml_b}");

    // `alt-m` cycles modes: YAML -> Describe -> Events -> Explain -> YAML.
    app.handle_key(alt(KeyCode::Char('m'))).unwrap();
    assert_eq!(app.preview.mode, PreviewMode::Describe);
    app.handle_key(alt(KeyCode::Char('m'))).unwrap();
    assert_eq!(app.preview.mode, PreviewMode::Events);
    app.handle_key(alt(KeyCode::Char('m'))).unwrap();
    assert_eq!(app.preview.mode, PreviewMode::Explain);
    app.handle_key(alt(KeyCode::Char('m'))).unwrap();
    assert_eq!(app.preview.mode, PreviewMode::Yaml);
    assert!(app.preview.task.is_none());

    // `alt-p` turns preview back off.
    app.handle_key(alt(KeyCode::Char('p'))).unwrap();
    assert!(!app.preview.enabled);
}

#[tokio::test]
async fn preview_palette_command_and_argument_completions() {
    let (mut app, _rx) = test_app();
    app.switch_kind("pods");
    apply(&mut app, pod_json("web", "1", "Running", "uid-web"));

    // Bare `:preview` toggles on.
    palette(&mut app, "preview");
    assert!(app.preview.enabled);
    assert_eq!(app.preview.layout, PreviewLayout::Right);
    assert_eq!(app.preview.mode, PreviewMode::Yaml);

    // Combined mode + layout subarguments.
    palette(&mut app, "preview describe bottom");
    assert!(app.preview.enabled);
    assert_eq!(app.preview.layout, PreviewLayout::Bottom);
    assert_eq!(app.preview.mode, PreviewMode::Describe);

    palette(&mut app, "preview events right");
    assert!(app.preview.enabled);
    assert_eq!(app.preview.layout, PreviewLayout::Right);
    assert_eq!(app.preview.mode, PreviewMode::Events);

    palette(&mut app, "preview explain");
    assert!(app.preview.enabled);
    assert_eq!(app.preview.mode, PreviewMode::Explain);

    // Invalid subargument warns and leaves current settings untouched.
    palette(&mut app, "preview bogus");
    assert!(app.flash_err);
    assert!(app.flash.contains("usage: :preview"), "{}", app.flash);
    assert_eq!(app.preview.mode, PreviewMode::Explain);
    assert_eq!(app.preview.layout, PreviewLayout::Right);

    palette(&mut app, "preview off");
    assert!(!app.preview.enabled);

    // Choosing a mode while off turns preview back on.
    palette(&mut app, "preview yaml");
    assert!(app.preview.enabled);
    assert_eq!(app.preview.mode, PreviewMode::Yaml);

    // Palette argument completion suggests preview subarguments after `:preview `.
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    for ch in "preview bot".chars() {
        app.handle_key(press(KeyCode::Char(ch))).unwrap();
    }
    assert_eq!(
        app.cmd_suggestions.first().map(|s| s.label.as_str()),
        Some("bottom")
    );
    app.handle_key(press(KeyCode::Enter)).unwrap();
    assert_eq!(app.preview.layout, PreviewLayout::Bottom);
}

#[tokio::test]
async fn preview_config_apply_reload_and_context_overrides() {
    let _theme = crate::theme::test_guard();
    let dir = std::env::temp_dir().join(format!("sofka-preview-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_config(
        &dir,
        r#"
[preview]
enabled = true
layout = "bottom"
mode = "yaml"
min_width = 100
percent = 95
"#,
    );
    write_config(
        &dir.join("clusters/prod/admin"),
        r#"
[preview]
enabled = true
layout = "right"
mode = "events"
min_width = 130
percent = 35
"#,
    );

    let (mut app, _rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));
    let resolved = app.config.resolve("test", "test-cluster");
    let applied = app.apply_config(resolved, ConfigApplyMode::Startup);

    assert!(app.preview.enabled);
    assert_eq!(app.preview.layout, PreviewLayout::Bottom);
    assert_eq!(app.preview.mode, PreviewMode::Yaml);
    assert_eq!(app.preview.min_width, 100);
    assert_eq!(app.preview.percent, 70, "percent > 70 must clamp to 70");
    assert!(
        applied
            .warnings
            .iter()
            .any(|w| w.contains("preview: percent 95")),
        "{:?}",
        applied.warnings
    );

    // User toggles preview off in-session; `:reload` without changing `enabled`
    // in config preserves the session toggle while updating other fields.
    app.handle_key(alt(KeyCode::Char('p'))).unwrap();
    assert!(!app.preview.enabled);
    write_config(
        &dir,
        r#"
[preview]
enabled = true
layout = "right"
mode = "yaml"
min_width = 110
percent = 50
"#,
    );
    palette(&mut app, "reload");
    assert!(
        !app.preview.enabled,
        "session toggle should survive :reload when config enabled did not change"
    );
    assert_eq!(app.preview.layout, PreviewLayout::Right);
    assert_eq!(app.preview.min_width, 110);
    assert_eq!(app.preview.percent, 50);

    // Switching to prod/admin picks up its per-context override.
    palette(&mut app, "ctx admin");
    let mut cluster = Cluster::fake_with_context("admin");
    cluster.cluster_name = "prod".into();
    app.handle_msg(Msg::ContextSwitched {
        generation: app.generation,
        name: "admin".into(),
        result: Ok(Box::new(cluster)),
    });
    assert_eq!(app.preview.mode, PreviewMode::Events);
    assert_eq!(app.preview.min_width, 130);
    assert_eq!(app.preview.percent, 35);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn preview_async_debounce_cancels_stale_and_filters_epoch_and_generation() {
    let (mut app, mut rx) = test_app();
    app.switch_kind("pods");
    for i in 0..5 {
        apply(
            &mut app,
            pod_json(&format!("pod-{i}"), "1", "Running", &format!("uid-{i}")),
        );
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    app.preview.debounce = Duration::from_millis(60);
    app.preview.fetcher = Some(Arc::new(move |mode, target| {
        let calls = Arc::clone(&calls_cb);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            match mode {
                PreviewMode::Describe => {
                    PreviewContent::Document(vec![format!("Name: {}", target.name)])
                }
                PreviewMode::Events => PreviewContent::Events(vec![
                    EventLine::status("LAST SEEN TYPE REASON COUNT MESSAGE"),
                    EventLine {
                        text: format!("1m Warning BackOff 3 {}", target.name),
                        normal: false,
                    },
                ]),
                PreviewMode::Explain => PreviewContent::Explain(vec![crate::explain::Finding {
                    indent: 0,
                    level: crate::explain::Level::Critical,
                    text: format!("CrashLoopBackOff on {}", target.name),
                    target: None,
                }]),
                PreviewMode::Yaml => PreviewContent::Document(vec![]),
            }
        })
    }));

    // Enable Describe mode and rapidly scroll across 4 more rows before debounce fires.
    palette(&mut app, "preview describe");
    for _ in 0..4 {
        app.handle_key(press(KeyCode::Char('j'))).unwrap();
    }
    assert_eq!(app.preview.target_name, "pod-4");
    assert!(app.preview.loading);

    // Wait for the single surviving debounced fetch to send Msg::PreviewReady.
    async fn recv_preview_ready(rx: &mut Receiver<Msg>) -> Msg {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let msg = rx.recv().await.expect("channel open");
                if matches!(msg, Msg::PreviewReady { .. }) {
                    return msg;
                }
            }
        })
        .await
        .expect("debounced preview fetch should complete")
    }

    let msg = recv_preview_ready(&mut rx).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "rapid j scrolling must debounce into a single fetch"
    );

    // Deliver a stale-epoch and stale-generation result first: both must be ignored.
    let req = app.preview.request;
    let genr = app.generation;
    let epoch = app.context_epoch;
    app.handle_msg(Msg::PreviewReady {
        epoch: epoch + 1,
        generation: genr,
        request: req,
        mode: PreviewMode::Describe,
        content: PreviewContent::Document(vec!["WRONG EPOCH".into()]),
    });
    assert!(app.preview.loading, "wrong epoch must be ignored");

    app.handle_msg(Msg::PreviewReady {
        epoch,
        generation: genr + 1,
        request: req,
        mode: PreviewMode::Describe,
        content: PreviewContent::Document(vec!["WRONG GEN".into()]),
    });
    assert!(app.preview.loading, "wrong generation must be ignored");

    app.handle_msg(Msg::PreviewReady {
        epoch,
        generation: genr,
        request: req.wrapping_sub(1),
        mode: PreviewMode::Describe,
        content: PreviewContent::Document(vec!["WRONG REQUEST".into()]),
    });
    assert!(app.preview.loading, "stale request must be ignored");

    // Now apply the matching message.
    app.handle_msg(msg);
    assert!(!app.preview.loading);
    assert_eq!(
        app.preview.doc.lines.iter().cloned().collect::<Vec<_>>(),
        vec!["Name: pod-4".to_string()]
    );

    // Test Events and Explain delivery too.
    app.preview.debounce = Duration::ZERO;
    palette(&mut app, "preview events");
    let ev_msg = recv_preview_ready(&mut rx).await;
    app.handle_msg(ev_msg);
    assert!(!app.preview.loading);
    assert!(app.preview.doc.lines[1].contains("pod-4"));

    palette(&mut app, "preview explain");
    let ex_msg = recv_preview_ready(&mut rx).await;
    app.handle_msg(ex_msg);
    assert!(!app.preview.loading);
    assert!(app.preview.doc.lines[0].contains("CrashLoopBackOff on pod-4"));

    // Context switch resets preview content and cancels pending fetches.
    app.preview.debounce = Duration::from_secs(10);
    app.handle_key(press(KeyCode::Char('k'))).unwrap();
    assert!(app.preview.loading);
    app.apply_context_switch(
        "other".into(),
        Box::new(Cluster::fake_with_context("other")),
    );
    assert!(!app.preview.loading);
    assert!(app.preview.task.is_none());
    assert!(app.preview.target_name.is_empty());
}

#[tokio::test]
async fn preview_follows_live_filter_and_handles_empty_selection_and_catalog_views() {
    let (mut app, _rx) = test_app();
    app.switch_kind("pods");
    apply(&mut app, pod_json("api-0", "1", "Running", "uid-1"));
    apply(&mut app, pod_json("worker-0", "1", "Running", "uid-2"));

    app.handle_key(alt(KeyCode::Char('p'))).unwrap();
    assert_eq!(app.preview.target_name, "api-0");

    // Typing `/` filter updates preview live to the narrowed row.
    app.handle_key(press(KeyCode::Char('/'))).unwrap();
    for ch in "worker".chars() {
        app.handle_key(press(KeyCode::Char(ch))).unwrap();
    }
    assert_eq!(app.preview.target_name, "worker-0");

    // Matching zero rows clears preview cleanly.
    for ch in "zzzz".chars() {
        app.handle_key(press(KeyCode::Char(ch))).unwrap();
    }
    assert!(app.preview.target_name.is_empty());
    assert_eq!(
        app.preview.doc.lines.front().map(String::as_str),
        Some("(no selection)")
    );
    app.handle_key(press(KeyCode::Esc)).unwrap();

    // Catalog view `:api-resources` shows an unavailable placeholder with no fetch.
    palette(&mut app, "api-resources");
    assert!(
        app.preview
            .doc
            .lines
            .front()
            .is_some_and(|l| l.contains("not available")),
        "{:?}",
        app.preview.doc.lines
    );
}

#[tokio::test]
async fn preview_resource_version_bump_updates_yaml_without_refetching_async_modes() {
    let (mut app, mut rx) = test_app();
    app.switch_kind("pods");
    apply(&mut app, pod_json("api-0", "1", "Running", "uid-1"));

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    app.preview.debounce = Duration::ZERO;
    app.preview.fetcher = Some(Arc::new(move |mode, target| {
        let calls = Arc::clone(&calls_cb);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            match mode {
                PreviewMode::Events => PreviewContent::Events(vec![
                    EventLine::status("LAST SEEN TYPE REASON COUNT MESSAGE"),
                    EventLine {
                        text: format!("1m Normal Started 1 {}", target.name),
                        normal: true,
                    },
                ]),
                PreviewMode::Describe => {
                    PreviewContent::Document(vec![format!("Name: {}", target.name)])
                }
                _ => PreviewContent::Document(vec![]),
            }
        })
    }));

    async fn recv_preview_ready(rx: &mut Receiver<Msg>) -> Msg {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let msg = rx.recv().await.expect("channel open");
                if matches!(msg, Msg::PreviewReady { .. }) {
                    return msg;
                }
            }
        })
        .await
        .expect("preview fetch should complete")
    }

    // Open preview in YAML mode: a resourceVersion bump updates YAML immediately.
    app.handle_key(alt(KeyCode::Char('p'))).unwrap();
    assert_eq!(app.preview.mode, PreviewMode::Yaml);
    apply(&mut app, pod_json("api-0", "2", "Running", "uid-1"));
    assert!(
        app.preview
            .doc
            .lines
            .iter()
            .any(|line| line.contains("nginx:2")),
        "YAML preview should update immediately on resourceVersion bump"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Switch to Events mode (`alt-m` twice: YAML -> Describe -> Events) and wait for completion.
    app.preview.debounce = Duration::from_secs(10);
    app.handle_key(alt(KeyCode::Char('m'))).unwrap();
    assert_eq!(app.preview.mode, PreviewMode::Describe);
    app.preview.debounce = Duration::ZERO;
    app.handle_key(alt(KeyCode::Char('m'))).unwrap();
    assert_eq!(app.preview.mode, PreviewMode::Events);
    let ev_msg = recv_preview_ready(&mut rx).await;
    app.handle_msg(ev_msg);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!app.preview.loading);
    let completed_req = app.preview.request;

    // A resourceVersion-only watch update for the same object must NOT trigger a refetch.
    apply(&mut app, pod_json("api-0", "3", "Running", "uid-1"));
    assert!(!app.preview.loading);
    assert!(app.preview.task.is_none());
    assert_eq!(app.preview.request, completed_req);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Also verify an in-flight async fetch is NOT cancelled by a resourceVersion bump.
    app.preview.debounce = Duration::from_secs(10);
    palette(&mut app, "preview describe");
    assert!(app.preview.loading);
    assert!(app.preview.task.is_some());
    let inflight_req = app.preview.request;
    apply(&mut app, pod_json("api-0", "4", "Running", "uid-1"));
    assert!(
        app.preview.loading && app.preview.task.is_some(),
        "in-flight async preview fetch must not be cancelled by a resourceVersion bump"
    );
    assert_eq!(app.preview.request, inflight_req);
}
