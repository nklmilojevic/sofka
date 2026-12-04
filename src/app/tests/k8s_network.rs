use super::*;
use crate::k8s::{ConnectError, ExecClient};
use k8s_openapi::jiff::SignedDuration;
use std::sync::atomic::AtomicUsize;

#[tokio::test]
async fn declining_auth_offer_from_connected_context_picker_returns_to_contexts() {
    for decline_key in [KeyCode::Esc, KeyCode::Char('n')] {
        let (mut app, _rx) = test_app();
        palette(&mut app, "ctx");
        assert_eq!(app.mode, Mode::Contexts);

        app.handle_msg(Msg::ContextSwitched {
            generation: app.generation,
            name: "eks".into(),
            result: Err(ConnectError {
                message: "MFA code required".into(),
                needs_input: true,
            }),
        });
        assert_eq!(app.mode, Mode::Confirm);

        app.handle_key(press(decline_key)).unwrap();
        assert_eq!(
            app.mode,
            Mode::Contexts,
            "declining auth offer opened from context picker must return to Mode::Contexts"
        );
    }
}

#[tokio::test]
async fn rediscovery_and_api_resources_refresh_use_independent_request_counters() {
    let (mut app, _rx) = test_app();
    palette(&mut app, "widgets");
    let rediscovery_req = app.rediscovery_request;
    let api_req_before = app.api_resources_request;

    // Opening `:api-resources` and refreshing it increments `api_resources_request`
    // without touching `rediscovery_request`.
    app.handle_key(ctrl(KeyCode::Char('a'))).unwrap();
    assert!(app.api_resources_active());
    app.handle_key(press(KeyCode::Char('r'))).unwrap();
    assert_eq!(app.rediscovery_request, rediscovery_req);
    assert_eq!(app.api_resources_request, api_req_before + 1);

    let widgets = crate::k8s::Discovery::from_legacy(vec![json!({
        "groupVersion": "example.io/v1",
        "resources": [
            {"name": "widgets", "kind": "Widget", "namespaced": true, "verbs": ["get", "list"]}
        ]
    })]);
    app.handle_msg(Msg::Rediscovered {
        epoch: app.context_epoch,
        request: rediscovery_req,
        result: Ok(Box::new(widgets)),
    });
    assert!(
        app.cluster.resolve("widgets").is_some(),
        "in-flight rediscovery must not be invalidated by an api-resources refresh"
    );
}

#[tokio::test]
async fn rediscovery_failure_surfaces_error_in_flash_via_palette() {
    let (mut app, _rx) = test_app();
    palette(&mut app, "widgets");
    let request = app.rediscovery_request;

    app.handle_msg(Msg::Rediscovered {
        epoch: app.context_epoch,
        request,
        result: Err("API discovery timed out after 30s".into()),
    });
    assert!(app.flash_err);
    assert!(
        app.flash.contains("No resource matches 'widgets'"),
        "{}",
        app.flash
    );
    assert!(
        app.flash
            .contains("API discovery failed: API discovery timed out after 30s"),
        "{}",
        app.flash
    );
}

#[tokio::test]
async fn short_lived_renewed_cert_does_not_storm_renewals_and_backoff_is_monotonic() {
    let now = Timestamp::now();
    let short_expiry = now + SignedDuration::from_secs(20);
    let (mut app, _rx) = app_with_pod();
    super::credentials::give_exec_certificate(&mut app, short_expiry);

    let mono = Instant::now();
    app.renew_credentials_with(now, mono);
    let attempt = app.credential_attempt.expect("renewal started");

    // Plugin hands back a different short-lived certificate (30s left, still
    // inside the 60s RENEW_BEFORE window).
    let replacement_expiry = now + SignedDuration::from_secs(30);
    let replacement =
        kube::Client::try_from(kube::Config::new("https://127.0.0.1:6443".parse().unwrap()))
            .unwrap()
            .with_valid_until(Some(replacement_expiry));
    app.apply_renewed_credentials_at(
        attempt,
        Ok(Box::new(ExecClient::new(replacement, b"short-lived-cert"))),
        now,
        mono,
    );
    assert!(app.credential_attempt.is_none());

    // Subsequent 1s ticks must NOT storm renewals even though the replacement
    // cert is inside RENEW_BEFORE, and a backward wall-clock jump must not
    // disturb the monotonic retry timer.
    app.renew_credentials_with(
        now + SignedDuration::from_secs(1),
        mono + Duration::from_secs(1),
    );
    assert!(
        app.credential_attempt.is_none(),
        "must not storm renewals every second for a short-lived certificate"
    );
    app.renew_credentials_with(
        now - SignedDuration::from_mins(5),
        mono + Duration::from_secs(10),
    );
    assert!(app.credential_attempt.is_none());

    // Once the monotonic retry delay elapses (30s), renewal runs again.
    app.renew_credentials_with(
        now + SignedDuration::from_secs(25),
        mono + Duration::from_secs(31),
    );
    assert!(app.credential_attempt.is_some());

    // UI stays responsive through handle_key.
    app.handle_key(press(KeyCode::Char('j'))).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn credential_renewal_timeout_surfaces_error_and_unblocks_future_attempts() {
    let (mut app, mut rx) = app_with_pod();
    let expired = Timestamp::now() - SignedDuration::from_hours(1);
    app.cluster.client =
        kube::Client::try_from(kube::Config::new("https://127.0.0.1:6443".parse().unwrap()))
            .unwrap()
            .with_valid_until(Some(expired));
    let mut config = kube::Config::new("https://127.0.0.1:6443".parse().unwrap());
    config.auth_info.exec = Some(
        serde_json::from_value(json!({
            "apiVersion": "client.authentication.k8s.io/v1",
            "command": "sh",
            "args": ["-c", "sleep 30"],
            "interactiveMode": "Never"
        }))
        .unwrap(),
    );
    app.cluster.keep_credential_source(config, b"old-cert");

    app.renew_credentials_with_timeout(
        Timestamp::now(),
        Instant::now(),
        Duration::from_millis(100),
    );
    assert!(app.credential_attempt.is_some());

    let msg = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msg = rx.recv().await.expect("channel open");
            if matches!(msg, Msg::CredentialsRenewed { .. }) {
                return msg;
            }
        }
    })
    .await
    .expect("renewal timeout message did not arrive");
    app.handle_msg(msg);

    assert!(app.credential_attempt.is_none());
    assert!(app.flash_err);
    assert!(
        app.flash.contains("credential renewal timed out"),
        "{}",
        app.flash
    );
    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    assert_eq!(app.mode, Mode::Command);
}

#[tokio::test]
async fn resumed_watch_200_followed_by_inline_error_does_not_clear_watch_error_flash() {
    use futures_util::stream;
    use hyper::body::{Bytes, Frame};

    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&attempts);
    let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
        let watch = request.uri().path().ends_with("/pods")
            && request
                .uri()
                .query()
                .is_some_and(|q| q.contains("watch=true"));
        let attempt = watch.then(|| seen.fetch_add(1, Ordering::SeqCst));
        async move {
            let disconnected = || std::io::Error::from(std::io::ErrorKind::ConnectionReset);
            let initial_bookmark = concat!(
                "{\"type\":\"BOOKMARK\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",",
                "\"metadata\":{\"resourceVersion\":\"10\",\"annotations\":",
                "{\"k8s.io/initial-events-end\":\"true\"}}}}\n"
            );
            let inline_error = concat!(
                "{\"type\":\"ERROR\",\"object\":{\"kind\":\"Status\",\"apiVersion\":\"v1\",",
                "\"status\":\"Failure\",\"reason\":\"InternalError\",",
                "\"message\":\"stream failed after 200\",\"code\":500}}\n"
            );
            let resumed_bookmark = concat!(
                "{\"type\":\"BOOKMARK\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",",
                "\"metadata\":{\"resourceVersion\":\"10\"}}}\n"
            );
            let frames = match attempt {
                // Attempt 0: initial sync succeeds, then body drops to trigger WatchError.
                Some(0) => stream::iter(vec![
                    Ok(Frame::data(Bytes::from_static(initial_bookmark.as_bytes()))),
                    Err(disconnected()),
                ])
                .boxed(),
                // Attempt 1: HTTP 200 OK followed immediately by inline ERROR event.
                // Must NOT emit WatchRecovered!
                Some(1) => stream::iter(vec![Ok(Frame::data(Bytes::from_static(
                    inline_error.as_bytes(),
                )))])
                .boxed(),
                // Attempt 2: HTTP 200 OK followed by a genuine BOOKMARK event -> recovers.
                Some(_) => stream::iter(vec![Ok(Frame::data(Bytes::from_static(
                    resumed_bookmark.as_bytes(),
                )))])
                .chain(stream::pending())
                .boxed(),
                None => stream::iter(vec![Ok(Frame::data(Bytes::from_static(b"{}")))]).boxed(),
            };
            Ok::<_, kube::Error>(http::Response::new(http_body_util::StreamBody::new(frames)))
        }
    });

    let (mut app, mut rx) = test_app();
    app.cluster.client = kube::Client::new(service, "default");
    type_resource_query(&mut app, "pods");

    let mut saw_attempt_1_error = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.unwrap();
            let recovered = matches!(msg, Msg::WatchRecovered { .. });
            if let Msg::WatchError { error, .. } = &msg
                && error.contains("stream failed after 200")
            {
                saw_attempt_1_error = true;
            }
            if recovered && !saw_attempt_1_error {
                panic!("WatchRecovered emitted prematurely on 200 OK + inline ERROR");
            }
            app.handle_msg(msg);
            if recovered && saw_attempt_1_error {
                break;
            }
        }
    })
    .await
    .expect("watch did not recover after genuine bookmark");

    assert!(saw_attempt_1_error);
    assert!(app.flash.is_empty(), "{}", app.flash);
    assert!(!app.flash_err);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    app.handle_key(press(KeyCode::Char('q'))).unwrap();
}

#[tokio::test]
async fn palette_prefers_builtin_k8s_groups_and_aligns_bare_and_short_names() {
    let (mut app, _rx) = test_app();
    app.cluster
        .apply_discovery(crate::k8s::Discovery::from_legacy(vec![
            json!({
                "groupVersion": "acme.io/v1",
                "resources": [
                    {"name": "leases", "kind": "Lease", "namespaced": true, "verbs": ["list"], "shortNames": ["ls"]},
                    {"name": "widgets", "kind": "Widget", "namespaced": true, "verbs": ["list"], "shortNames": ["wg"]}
                ]
            }),
            json!({
                "groupVersion": "coordination.k8s.io/v1",
                "resources": [
                    {"name": "leases", "kind": "Lease", "namespaced": true, "verbs": ["list"], "shortNames": ["ls"]}
                ]
            }),
            json!({
                "groupVersion": "zeta.io/v1",
                "resources": [
                    {"name": "widgets", "kind": "Widget", "namespaced": true, "verbs": ["list"], "shortNames": ["wg"]}
                ]
            }),
        ]));

    for cmd in ["leases", "ls"] {
        palette(&mut app, cmd);
        assert_eq!(
            app.kind.as_ref().unwrap().ar.group,
            "coordination.k8s.io",
            ":{cmd}"
        );
    }
    for cmd in ["widgets", "wg"] {
        palette(&mut app, cmd);
        assert_eq!(app.kind.as_ref().unwrap().ar.group, "acme.io", ":{cmd}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn exec_auth_non_sso_error_preserves_sanitized_stderr_in_disconnected_picker() {
    let mut config = kube::Config::new("https://127.0.0.1:1".parse().unwrap());
    config.auth_info.exec = Some(
        serde_json::from_value(json!({
            "command": "sh",
            "args": ["-c", "echo 'No role associated with profile prod; token=top-secret' >&2; exit 1"]
        }))
        .unwrap(),
    );
    let error = crate::k8s::build_client(config, false, false)
        .await
        .err()
        .unwrap();
    let (mut app, _rx) = test_app();
    app.cluster.connected = false;
    app.start_disconnected(&error.to_string(), None);
    assert_eq!(app.mode, Mode::Contexts);
    assert!(app.flash_err);
    assert!(!app.flash.contains("aws sso login"), "{}", app.flash);
    assert!(
        app.flash.contains("No role associated with profile prod"),
        "{}",
        app.flash
    );
    assert!(!app.flash.contains("top-secret"), "{}", app.flash);
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);
}

#[tokio::test]
async fn provider_autodiscovery_multi_namespace_ambiguity_surfaces_error_on_log_key() {
    let service = tower::service_fn(|req: http::Request<kube::client::Body>| async move {
        let query = req.uri().query().unwrap_or_default();
        let items = if query.contains("victoria-logs-single") {
            json!([
                {
                    "metadata": {"name": "vlogs", "namespace": "a-tenant"},
                    "spec": {"ports": [{"name": "http", "port": 9428}]}
                },
                {
                    "metadata": {"name": "vlogs", "namespace": "monitoring"},
                    "spec": {"ports": [{"name": "http", "port": 9428}]}
                }
            ])
        } else {
            json!([])
        };
        let body = json!({
            "apiVersion": "v1",
            "kind": "ServiceList",
            "items": items
        })
        .to_string();
        Ok::<_, std::convert::Infallible>(
            http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(kube::client::Body::from(body.into_bytes()))
                .unwrap(),
        )
    });
    let (mut app, mut rx) = app_with_pod();
    app.cluster.client = kube::Client::new(service, "default");
    app.log_provider = Some(crate::providers::LogProvider::default());

    app.handle_key(press(KeyCode::Char('L'))).unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msg = rx.recv().await.expect("channel open");
            if matches!(msg, Msg::LogLines { .. }) {
                return msg;
            }
        }
    })
    .await
    .expect("expected LogLines error on ambiguous multi-namespace autodiscovery");
    app.handle_msg(msg);
    assert!(
        app.logs.view.lines.iter().any(|l| {
            l.contains("[error]") && l.contains("a-tenant") && l.contains("monitoring")
        }),
        "{:?}",
        app.logs.view.lines
    );
}

#[tokio::test]
async fn loki_autodiscovery_fallback_detects_labels_retitles_and_streams_logs() {
    let service = tower::service_fn(|req: http::Request<kube::client::Body>| async move {
        let path = req.uri().path();
        let query = req.uri().query().unwrap_or_default();
        if path.contains("/proxy/loki/api/v1/labels") {
            let body = json!({
                "status": "success",
                "data": [
                    "kubernetes_namespace",
                    "kubernetes_pod_name",
                    "kubernetes_container_name"
                ]
            })
            .to_string();
            return Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(kube::client::Body::from(body.into_bytes()))
                    .unwrap(),
            );
        }
        if path.contains("/proxy/loki/api/v1/query_range") {
            let body = json!({
                "status": "success",
                "data": {
                    "resultType": "streams",
                    "result": [{
                        "stream": {
                            "kubernetes_namespace": "default",
                            "kubernetes_pod_name": "api",
                            "kubernetes_container_name": "app"
                        },
                        "values": [["1700000001000000000", "hello from loki"]]
                    }]
                }
            })
            .to_string();
            return Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(kube::client::Body::from(body.into_bytes()))
                    .unwrap(),
            );
        }
        // Service discovery: no VictoriaLogs, one Loki gateway in monitoring.
        let selector = form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == "labelSelector")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        let items = if selector == "app.kubernetes.io/name=loki,app.kubernetes.io/component=gateway"
        {
            json!([{
                "metadata": {
                    "name": "loki-gateway",
                    "namespace": "monitoring",
                    "labels": {
                        "app.kubernetes.io/name": "loki",
                        "app.kubernetes.io/component": "gateway"
                    }
                },
                "spec": {"ports": [{"name": "http-metrics", "port": 80}]}
            }])
        } else {
            json!([])
        };
        let body = json!({
            "apiVersion": "v1",
            "kind": "ServiceList",
            "items": items
        })
        .to_string();
        Ok::<_, std::convert::Infallible>(
            http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(kube::client::Body::from(body.into_bytes()))
                .unwrap(),
        )
    });

    let (mut app, mut rx) = app_with_pod();
    app.cluster.client = kube::Client::new(service, "default");
    assert!(app.log_provider.is_none());

    app.handle_key(press(KeyCode::Char('L'))).unwrap();
    assert_eq!(app.mode, Mode::Logs);

    let mut saw_discovered = false;
    let mut saw_log = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(saw_discovered && saw_log) {
            let msg = rx.recv().await.expect("channel open");
            if matches!(msg, Msg::LogProviderDiscovered { .. }) {
                saw_discovered = true;
            }
            app.handle_msg(msg);
            if app
                .logs
                .view
                .lines
                .iter()
                .any(|l| l.contains("hello from loki"))
            {
                saw_log = true;
            }
        }
    })
    .await
    .expect("expected Loki discovery and log line");

    assert!(
        app.logs.view.title.contains("loki (1h)"),
        "title should retitle to loki on discovery: {}",
        app.logs.view.title
    );
    let provider = app.log_provider.as_ref().expect("provider cached");
    assert_eq!(provider.kind_label(), "loki");
    assert_eq!(
        provider.field_names(),
        "kubernetes_namespace/kubernetes_pod_name/kubernetes_container_name"
    );
}
