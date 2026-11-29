use super::*;

#[tokio::test]
async fn reload_removes_deleted_aliases_and_restores_shadowed_builtins() {
    let dir = std::env::temp_dir().join(format!("sofka-reload-aliases-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_config(
        &dir,
        "[aliases]\nzzdep = \"deployments\"\nhr = \"services\"\n",
    );

    let (mut app, _rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));

    palette(&mut app, "reload");
    assert!(!app.flash_err, "{}", app.flash);
    palette(&mut app, "zzdep");
    assert_eq!(app.kind_plural, "deployments");
    palette(&mut app, "hr");
    assert_eq!(app.kind_plural, "services");

    // Delete `zzdep` and `hr` from config, replace with `zzsvc`.
    write_config(&dir, "[aliases]\nzzsvc = \"services\"\n");
    palette(&mut app, "reload");
    assert!(!app.flash_err, "{}", app.flash);

    assert!(
        app.cluster.resolve("zzdep").is_none(),
        "deleted user alias must be removed from cluster registry"
    );
    palette(&mut app, "pods");
    assert_eq!(app.kind_plural, "pods");
    palette(&mut app, "zzdep");
    assert_eq!(
        app.kind_plural, "pods",
        "deleted alias must not resolve after :reload"
    );
    assert!(
        app.flash.contains("zzdep") && app.pending_rediscovery.is_some(),
        "deleted alias must miss lookup and trigger rediscovery, got flash={:?}",
        app.flash
    );

    palette(&mut app, "hr");
    assert_eq!(
        app.kind_plural, "helmreleases",
        "built-in/CRD alias shadowed by a deleted user alias must be restored"
    );
    palette(&mut app, "zzsvc");
    assert_eq!(app.kind_plural, "services");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn context_switch_updates_forwards_notify_and_merges_all_warnings() {
    let _theme = crate::theme::test_guard();
    let dir = std::env::temp_dir().join(format!("sofka-ctx-config-apply-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_config(
        &dir,
        r#"
[[forwards]]
name = "base-pf"
target = "svc/base"
namespace = "default"
ports = "8080:80"

[notify]
bell = true
desktop = "osc777"
"#,
    );
    write_config(
        &dir.join("clusters/test-cluster/test"),
        r#"
[views."pods:custom"]
columns = [{ name = "NAME", builtin = "NAME" }]
"#,
    );
    write_config(
        &dir.join("clusters/prod/admin"),
        r#"
[[forwards]]
name = "bad-pf"
target = "svc/api"
namespace = "default"
ports = "0:80"

[notify]
bell = false
desktop = "bogus-proto"

[providers.logs]
type = "unknown-logs"
url = "https://logs.example.com"

[providers.metrics]
type = "unknown-metrics"
url = "https://metrics.example.com"

[skin]
name = "no-such-skin"
cursor = "wavy"
"#,
    );

    let (mut app, _rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));
    palette(&mut app, "reload");
    assert!(app.config_warnings.is_empty(), "{:?}", app.config_warnings);
    assert_eq!(app.forwards_cfg.len(), 1);
    assert_eq!(app.forwards_cfg[0].name, "base-pf");
    assert_eq!(app.notify_cfg.desktop, "osc777");

    // Open pods in the custom layout so switching to prod (which drops it)
    // triggers a layout pruning warning.
    palette(&mut app, "pods");
    palette(&mut app, "layout custom");
    assert_eq!(app.layouts.get("pods").map(String::as_str), Some("custom"));

    palette(&mut app, "ctx admin");
    let mut cluster = Cluster::fake_with_context("admin");
    cluster.cluster_name = "prod".into();
    app.handle_msg(Msg::ContextSwitched {
        generation: app.generation,
        name: "admin".into(),
        result: Ok(Box::new(cluster)),
    });

    assert_eq!(app.forwards_cfg.len(), 1);
    assert_eq!(app.forwards_cfg[0].name, "bad-pf");
    assert!(!app.notify_cfg.bell);
    assert_eq!(app.notify_cfg.desktop, "bogus-proto");

    let joined = app.config_warnings.join("\n");
    for expected in [
        "forwards.bad-pf",
        "notify: desktop 'bogus-proto'",
        "unknown-logs",
        "unknown-metrics",
        "skin.name: unknown skin 'no-such-skin'",
        "skin.cursor: unknown cursor style 'wavy'",
        "layout 'custom' no longer exists",
    ] {
        assert!(
            joined.contains(expected),
            "missing warning {expected:?} in:\n{joined}"
        );
    }

    // `:config` renders all collected warnings in-app.
    palette(&mut app, "config");
    assert_eq!(app.mode, Mode::Detail);
    let doc = app
        .detail
        .lines
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    for expected in [
        "forwards.bad-pf",
        "notify: desktop 'bogus-proto'",
        "unknown-logs",
        "unknown-metrics",
        "skin.name: unknown skin 'no-such-skin'",
    ] {
        assert!(
            doc.contains(expected),
            "missing warning {expected:?} in :config view:\n{doc}"
        );
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn startup_apply_config_collects_warnings_and_preserves_session_toggles() {
    let _theme = crate::theme::test_guard();
    let dir = std::env::temp_dir().join(format!("sofka-startup-apply-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_config(
        &dir,
        r#"
compact_mode = true
detail_wrap = true
rbac_rule_list = true
mouse = true

[logs]
fullscreen = true

[providers.logs]
type = "nope-logs"
url = "https://logs.example.com"

[providers.metrics]
type = "nope-metrics"
url = "https://metrics.example.com"

[skin.colors]
bogus_swatch = "not-hex"
"#,
    );

    let (mut app, _rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));
    let resolved = app.config.resolve("test", "test-cluster");
    let applied = app.apply_config(resolved, ConfigApplyMode::Startup);

    assert!(app.compact);
    assert!(app.detail.wrap);
    assert!(app.rbac.rule_list);
    assert!(app.mouse_enabled);
    assert!(app.logs.fullscreen);

    let joined = applied.warnings.join("\n");
    for expected in ["nope-logs", "nope-metrics", "skin.colors.bogus_swatch"] {
        assert!(
            joined.contains(expected),
            "missing startup warning {expected:?} in:\n{joined}"
        );
    }
    assert_eq!(app.config_warnings, applied.warnings);

    // Toggle session preferences via handle_key, then reload and switch context.
    app.handle_key(ctrl(KeyCode::Char('e'))).unwrap();
    assert!(!app.compact);
    palette(&mut app, "mouse");
    assert!(!app.mouse_enabled);

    palette(&mut app, "reload");
    assert!(!app.compact, "session compact toggle must survive :reload");
    assert!(
        !app.mouse_enabled,
        "session :mouse toggle must survive :reload"
    );

    palette(&mut app, "ctx other");
    land_context(&mut app, "other");
    assert!(
        !app.compact,
        "session compact toggle must survive :ctx switch"
    );
    assert!(
        !app.mouse_enabled,
        "session :mouse toggle must survive :ctx switch"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn invalid_context_override_keeps_cluster_readonly_and_guardrails() {
    let _theme = crate::theme::test_guard();
    let dir = std::env::temp_dir().join(format!("sofka-ctx-bad-override-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_config(
        &dir,
        "readonly = false\n[skin]\nname = \"catppuccin-mocha\"\n",
    );
    write_config(
        &dir.join("conf.d"),
        "[[guardrails]]\nactions = [\"delete\"]\ndeny = true\n",
    );
    std::fs::rename(
        dir.join("conf.d/config.toml"),
        dir.join("conf.d/10-guard.toml"),
    )
    .unwrap();
    write_config(
        &dir.join("clusters/prod"),
        "readonly = true\n[skin]\nname = \"catppuccin-mocha\"\n",
    );
    write_config(
        &dir.join("clusters/prod/broken"),
        "readonly = \"yes\"\n[skin]\nname = \"no-such-skin\"\n",
    );

    let (mut app, _rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));
    app.session_skin = Some("catppuccin-mocha".into());

    palette(&mut app, "ctx broken");
    let mut cluster = Cluster::fake_with_context("broken");
    cluster.cluster_name = "prod".into();
    app.handle_msg(Msg::ContextSwitched {
        generation: app.generation,
        name: "broken".into(),
        result: Ok(Box::new(cluster)),
    });

    assert!(
        app.readonly,
        "cluster readonly=true must survive an invalid context override"
    );
    assert_eq!(app.guardrails.len(), 1);
    assert_eq!(app.active_skin.as_deref(), Some("catppuccin-mocha"));
    assert!(
        app.config_warnings
            .iter()
            .any(|w| w.contains("broken") && w.contains("readonly")),
        "{:?}",
        app.config_warnings
    );
    assert!(
        !app.config_warnings
            .iter()
            .any(|w| w.contains("no-such-skin")),
        "rejected override must not leak skin warnings: {:?}",
        app.config_warnings
    );

    // Confirm mutating delete is actually blocked via handle_key.
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web-0", "namespace": "default"}
        }),
    );
    app.table_state.select(Some(0));
    app.handle_key(ctrl(KeyCode::Char('d'))).unwrap();
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash.contains("read-only"), "{}", app.flash);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn shift_key_chords_dispatch_distinctly_through_handle_key() {
    let dir = std::env::temp_dir().join(format!("sofka-shift-chords-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_config(
        &dir,
        r#"
favorite_namespaces = ["kube-system"]

[[bookmarks]]
key = "ctrl-shift-a"
name = "Services bookmark"
resource = "services"

[[bookmarks]]
key = "shift-space"
name = "Deployments bookmark"
resource = "deployments"

[[bookmarks]]
key = "shift-1"
name = "Bad shifted digit"
resource = "nodes"
"#,
    );

    let (mut app, _rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));
    palette(&mut app, "reload");

    // `shift-1` surfaces a validation warning on `:reload` and `:config`, while
    // `ctrl-shift-a` and `shift-space` are valid and not hidden by `ctrl-a` or `space`.
    assert_eq!(app.config_warnings.len(), 1, "{:?}", app.config_warnings);
    assert!(
        app.config_warnings[0].contains("Bad shifted digit")
            && app.config_warnings[0].contains("bind the resulting character"),
        "{:?}",
        app.config_warnings
    );
    palette(&mut app, "config");
    assert_eq!(app.mode, Mode::Detail);
    let doc = app
        .detail
        .lines
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(doc.contains("Bad shifted digit"), "{doc}");
    app.handle_key(press(KeyCode::Esc)).unwrap();

    // Open pods with one row so `space` can mark it.
    palette(&mut app, "pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web-0", "namespace": "default"}
        }),
    );
    app.table_state.select(Some(0));

    // `ctrl-shift-a` (lowercase or uppercase char with CONTROL|SHIFT) fires the
    // bookmark, whereas plain `ctrl-a` fires built-in `:api-resources`.
    for ch in ['a', 'A'] {
        palette(&mut app, "pods");
        app.handle_key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ))
        .unwrap();
        assert_eq!(app.kind_plural, "services", "ctrl-shift-{ch}");
        assert!(!app.api_resources_active(), "ctrl-shift-{ch}");
    }
    palette(&mut app, "pods");
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL))
        .unwrap();
    assert!(
        app.api_resources_active(),
        "plain ctrl-a must trigger api-resources, not ctrl-shift-a bookmark"
    );

    // Plain `space` marks the row and does not trigger `shift-space`;
    // `shift-space` fires the bookmark without marking.
    palette(&mut app, "pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web-0", "namespace": "default"}
        }),
    );
    app.table_state.select(Some(0));
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE))
        .unwrap();
    assert_eq!(app.kind_plural, "pods");
    assert_eq!(
        app.marked.len(),
        1,
        "plain space must mark the selected row"
    );

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT))
        .unwrap();
    assert_eq!(
        app.kind_plural, "deployments",
        "shift-space must trigger the shift-space bookmark"
    );

    // Rejected `shift-1` bookmark must never fire on plain `1` (which selects
    // favorite namespace #1 instead).
    palette(&mut app, "pods");
    assert_eq!(app.namespace, "default");
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE))
        .unwrap();
    assert_eq!(app.kind_plural, "pods");
    assert_eq!(app.namespace, "kube-system");

    std::fs::remove_dir_all(&dir).unwrap();
}
