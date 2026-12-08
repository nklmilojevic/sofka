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

    palette(&mut app, "pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web-0", "namespace": "default"}
        }),
    );
    app.table_state.select(Some(0));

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

    palette(&mut app, "pods");
    assert_eq!(app.namespace, "default");
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE))
        .unwrap();
    assert_eq!(app.kind_plural, "pods");
    assert_eq!(app.namespace, "kube-system");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn provider_auth_config_layering_and_invalid_metrics_do_not_fallback() {
    let _theme = crate::theme::test_guard();
    let dir =
        std::env::temp_dir().join(format!("sofka-provider-auth-layer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_config(
        &dir,
        r#"
[providers.logs]
type = "loki"
url = "https://loki.prod.example"
auth = "kubeconfig"

[providers.metrics]
type = "prometheus"
url = "https://thanos.prod.example"
auth = "kubeconfig"
"#,
    );
    write_config(
        &dir.join("clusters/dev/local"),
        r#"
[providers.logs]
url = "http://localhost:3100"
auth = "none"

[providers.metrics]
url = "http://localhost:9090"
auth = "none"
"#,
    );
    write_config(
        &dir.join("clusters/bad/broken"),
        r#"
[providers.logs]
url = "http://insecure-loki.local"

[providers.metrics]
url = "http://insecure-prom.local"
"#,
    );

    let (mut app, _rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));
    palette(&mut app, "reload");
    assert!(app.config_warnings.is_empty(), "{:?}", app.config_warnings);
    assert_eq!(
        app.log_provider().unwrap().location(),
        "https://loki.prod.example"
    );
    assert_eq!(
        app.metrics_provider().unwrap().location(),
        "https://thanos.prod.example"
    );

    palette(&mut app, "ctx local");
    let mut local = Cluster::fake_with_context("local");
    local.cluster_name = "dev".into();
    app.handle_msg(Msg::ContextSwitched {
        generation: app.generation,
        name: "local".into(),
        result: Ok(Box::new(local)),
    });
    assert!(app.config_warnings.is_empty(), "{:?}", app.config_warnings);
    assert_eq!(
        app.log_provider().unwrap().location(),
        "http://localhost:3100"
    );
    assert_eq!(
        app.metrics_provider().unwrap().location(),
        "http://localhost:9090"
    );

    palette(&mut app, "ctx broken");
    let mut broken = Cluster::fake_with_context("broken");
    broken.cluster_name = "bad".into();
    app.handle_msg(Msg::ContextSwitched {
        generation: app.generation,
        name: "broken".into(),
        result: Ok(Box::new(broken)),
    });
    assert!(matches!(app.log_backend, LogBackendState::Invalid));
    assert!(matches!(app.metrics_backend, MetricsBackendState::Invalid));
    let joined = app.config_warnings.join("\n");
    assert!(
        joined.contains("providers.logs: auth = \"kubeconfig\" requires an https:// url"),
        "{joined}"
    );
    assert!(
        joined.contains("providers.metrics: auth = \"kubeconfig\" requires an https:// url"),
        "{joined}"
    );

    palette(&mut app, "pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "web-0", "namespace": "default"},
            "spec": {"containers": [{"name": "app"}]}
        }),
    );
    app.table_state.select(Some(0));

    app.handle_key(press(KeyCode::Char('L'))).unwrap();
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash_err);
    assert!(
        app.flash.contains("[providers.logs] is invalid"),
        "{}",
        app.flash
    );

    palette(&mut app, "rightsize");
    assert_eq!(app.mode, Mode::Table);
    assert!(app.flash_err);
    assert!(
        app.flash.contains("[providers.metrics] is invalid"),
        "{}",
        app.flash
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

async fn recv_until<F>(
    app: &mut App,
    rx: &mut mpsc::Receiver<Msg>,
    timeout: Duration,
    mut predicate: F,
) where
    F: FnMut(&App) -> bool,
{
    tokio::time::timeout(timeout, async {
        while !predicate(app) {
            let msg = rx.recv().await.expect("channel open");
            app.handle_msg(msg);
        }
    })
    .await
    .expect("timed out waiting for expected UI state");
}

#[tokio::test]
async fn provider_kubeconfig_auth_fails_closed_via_handle_key_and_follows_context_switch() {
    let _theme = crate::theme::test_guard();
    let dir = std::env::temp_dir().join(format!("sofka-provider-auth-fail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write_config(
        &dir,
        r#"
[providers.logs]
type = "loki"
url = "https://loki.example.test"
auth = "kubeconfig"

[providers.metrics]
type = "prometheus"
url = "https://thanos.example.test"
auth = "kubeconfig"
"#,
    );

    let (mut app, mut rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));
    app.cluster
        .set_bearer_auth(crate::legacy_tls::KubeBearerAuth::unavailable(
            crate::legacy_tls::BearerAuthUnavailable::ClientCertificate,
        ));
    palette(&mut app, "reload");
    assert!(app.config_warnings.is_empty(), "{:?}", app.config_warnings);

    palette(&mut app, "pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "api-0", "namespace": "default"},
            "spec": {"containers": [{"name": "app"}]}
        }),
    );
    app.table_state.select(Some(0));

    app.handle_key(press(KeyCode::Char('L'))).unwrap();
    assert_eq!(app.mode, Mode::Logs);
    recv_until(&mut app, &mut rx, Duration::from_secs(2), |app| {
        app.logs
            .view
            .lines
            .iter()
            .any(|line| line.contains("[error]") && line.contains("client certificate"))
    })
    .await;
    assert!(
        !app.logs
            .view
            .lines
            .iter()
            .any(|line| line.contains("field detection failed")),
        "auth error during field detection must stop log startup: {:?}",
        app.logs.view.lines
    );

    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);

    palette(&mut app, "rightsize");
    recv_until(&mut app, &mut rx, Duration::from_secs(2), |app| {
        app.mode == Mode::Detail
    })
    .await;
    let doc = app
        .detail
        .lines
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(doc.contains("client certificate"), "{doc}");

    app.handle_key(press(KeyCode::Esc)).unwrap();
    palette(&mut app, "ctx basic-ctx");
    let mut basic = Cluster::fake_with_context("basic-ctx");
    basic.set_bearer_auth(crate::legacy_tls::KubeBearerAuth::unavailable(
        crate::legacy_tls::BearerAuthUnavailable::BasicAuth,
    ));
    app.handle_msg(Msg::ContextSwitched {
        generation: app.generation,
        name: "basic-ctx".into(),
        result: Ok(Box::new(basic)),
    });

    palette(&mut app, "pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "api-1", "namespace": "default"},
            "spec": {"containers": [{"name": "app"}]}
        }),
    );
    app.table_state.select(Some(0));

    app.handle_key(press(KeyCode::Char('L'))).unwrap();
    assert_eq!(app.mode, Mode::Logs);
    recv_until(&mut app, &mut rx, Duration::from_secs(2), |app| {
        app.logs
            .view
            .lines
            .iter()
            .any(|line| line.contains("[error]") && line.contains("basic auth"))
    })
    .await;

    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn failing_exec_refresh_runs_once_for_provider_logs_and_rightsize() {
    use k8s_openapi::jiff::{SignedDuration, Timestamp};

    let _theme = crate::theme::test_guard();
    let dir = std::env::temp_dir().join(format!("sofka-provider-exec-once-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let count_path = dir.join("exec-count.txt");
    let expired = (Timestamp::now() - SignedDuration::from_secs(10)).to_string();

    let mut cfg = kube::Config::new("https://127.0.0.1:6443".parse().unwrap());
    cfg.auth_info.exec = Some(
        serde_json::from_value(json!({
            "apiVersion": "client.authentication.k8s.io/v1",
            "command": "sh",
            "args": [
                "-c",
                "n=$(cat \"$COUNT_FILE\" 2>/dev/null || echo 0); n=$((n + 1)); printf '%s' \"$n\" > \"$COUNT_FILE\"; if [ \"$n\" = \"1\" ]; then printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\"kind\":\"ExecCredential\",\"status\":{\"token\":\"initial\",\"expirationTimestamp\":\"%s\"}}' \"$EXP\"; else printf 'Enter MFA code: ' >&2; exit 1; fi"
            ],
            "interactiveMode": "Never",
            "env": [
                {"name": "COUNT_FILE", "value": count_path.to_string_lossy()},
                {"name": "EXP", "value": expired}
            ]
        }))
        .unwrap(),
    );
    let built = crate::k8s::build_exec_client(cfg, false, false)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&count_path).unwrap(), "1");

    write_config(
        &dir,
        r#"
[providers.logs]
type = "loki"
url = "https://loki.example.test"
auth = "kubeconfig"

[providers.metrics]
type = "prometheus"
url = "https://thanos.example.test"
auth = "kubeconfig"
"#,
    );

    let (mut app, mut rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));
    app.cluster.set_bearer_auth(built.bearer_auth);
    palette(&mut app, "reload");
    assert!(app.config_warnings.is_empty(), "{:?}", app.config_warnings);

    palette(&mut app, "pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "api-0", "namespace": "default"},
            "spec": {"containers": [{"name": "app"}, {"name": "sidecar"}]}
        }),
    );
    app.table_state.select(Some(0));

    app.handle_key(press(KeyCode::Char('L'))).unwrap();
    assert_eq!(app.mode, Mode::Logs);
    recv_until(&mut app, &mut rx, Duration::from_secs(2), |app| {
        app.logs
            .view
            .lines
            .iter()
            .any(|line| line.contains("[error]") && line.contains("MFA code required"))
    })
    .await;
    assert!(
        !app.logs
            .view
            .lines
            .iter()
            .any(|line| line.contains("field detection failed")),
        "{:?}",
        app.logs.view.lines
    );
    assert_eq!(std::fs::read_to_string(&count_path).unwrap(), "2");

    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);

    write_config(
        &dir,
        r#"
[providers.logs]
type = "victorialogs"
url = "https://vlogs.example.test"
auth = "kubeconfig"

[providers.metrics]
type = "prometheus"
url = "https://thanos.example.test"
auth = "kubeconfig"
"#,
    );
    palette(&mut app, "reload");
    assert!(app.config_warnings.is_empty(), "{:?}", app.config_warnings);

    app.handle_key(press(KeyCode::Char('L'))).unwrap();
    assert_eq!(app.mode, Mode::Logs);
    recv_until(&mut app, &mut rx, Duration::from_secs(2), |app| {
        app.logs
            .view
            .lines
            .iter()
            .any(|line| line.contains("[error]") && line.contains("MFA code required"))
    })
    .await;
    assert!(
        !app.logs
            .view
            .lines
            .iter()
            .any(|line| line.contains("field detection failed")),
        "{:?}",
        app.logs.view.lines
    );
    assert_eq!(std::fs::read_to_string(&count_path).unwrap(), "3");

    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);

    palette(&mut app, "rightsize");
    recv_until(&mut app, &mut rx, Duration::from_secs(2), |app| {
        app.mode == Mode::Detail
    })
    .await;
    let doc = app
        .detail
        .lines
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(doc.contains("MFA code required"), "{doc}");
    assert_eq!(std::fs::read_to_string(&count_path).unwrap(), "4");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn credential_timeout_during_field_detection_does_not_retry_refresh() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _theme = crate::theme::test_guard();
    let dir = std::env::temp_dir().join(format!(
        "sofka-provider-auth-timeout-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);

    for (kind, url) in [
        ("loki", "https://loki.example.test"),
        ("victorialogs", "https://vlogs.example.test"),
    ] {
        write_config(
            &dir,
            &format!(
                r#"
[providers.logs]
type = {kind:?}
url = {url:?}
auth = "kubeconfig"
"#
            ),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let (mut app, mut rx) = test_app();
        app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));
        app.cluster
            .set_bearer_auth(crate::legacy_tls::KubeBearerAuth::counting_pending(
                Arc::clone(&calls),
            ));
        palette(&mut app, "reload");
        assert!(app.config_warnings.is_empty(), "{:?}", app.config_warnings);

        palette(&mut app, "pods");
        apply(
            &mut app,
            json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "api-0", "namespace": "default"},
                "spec": {"containers": [{"name": "app"}]}
            }),
        );
        app.table_state.select(Some(0));

        app.handle_key(press(KeyCode::Char('L'))).unwrap();
        assert_eq!(app.mode, Mode::Logs);
        recv_until(&mut app, &mut rx, Duration::from_secs(60), |app| {
            app.logs
                .view
                .lines
                .iter()
                .any(|line| line.contains("[error]") && line.contains("authentication timed out"))
        })
        .await;
        assert!(
            !app.logs
                .view
                .lines
                .iter()
                .any(|line| line.contains("field detection failed")),
            "{kind}: {:?}",
            app.logs.view.lines
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{kind}");
    }

    std::fs::remove_dir_all(&dir).unwrap();
}
