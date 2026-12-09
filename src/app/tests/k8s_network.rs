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

    app.renew_credentials_with(
        now + SignedDuration::from_secs(25),
        mono + Duration::from_secs(31),
    );
    assert!(app.credential_attempt.is_some());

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
                Some(0) => stream::iter(vec![
                    Ok(Frame::data(Bytes::from_static(initial_bookmark.as_bytes()))),
                    Err(disconnected()),
                ])
                .boxed(),
                Some(1) => stream::iter(vec![Ok(Frame::data(Bytes::from_static(
                    inline_error.as_bytes(),
                )))])
                .boxed(),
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
    app.start_disconnected(&error.to_string(), LaunchTarget::default());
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
    app.log_backend = LogBackendState::Stream(Box::default());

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
    assert!(app.log_provider().is_none());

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
    let provider = app.log_provider().expect("provider cached");
    assert_eq!(provider.kind_label(), "loki");
    assert_eq!(
        provider.field_names(),
        "kubernetes_namespace/kubernetes_pod_name/kubernetes_container_name"
    );
}

fn pod_lookup_client(
    pod_name: &'static str,
    found_port: Option<u16>,
    missing_status: u16,
) -> (kube::Client, Arc<AtomicUsize>) {
    use futures_util::stream;
    use hyper::body::{Bytes, Frame};

    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    let expected_path = format!("/api/v1/namespaces/default/pods/{pod_name}");
    let service = tower::service_fn(move |req: http::Request<kube::client::Body>| {
        let path = req.uri().path().to_string();
        let is_watch = req.uri().query().is_some_and(|q| q.contains("watch=true"));
        let expected_path = expected_path.clone();
        let seen = Arc::clone(&seen);
        async move {
            if path == expected_path {
                seen.fetch_add(1, Ordering::SeqCst);
                let (status, body) = match found_port {
                    Some(port) => (
                        200,
                        json!({
                            "apiVersion": "v1",
                            "kind": "Pod",
                            "metadata": {
                                "name": pod_name,
                                "namespace": "default",
                                "uid": format!("{pod_name}-uid")
                            },
                            "spec": {
                                "containers": [{
                                    "name": "app",
                                    "ports": [{"containerPort": port}]
                                }]
                            },
                            "status": {
                                "phase": "Running",
                                "conditions": [{"type": "Ready", "status": "True"}]
                            }
                        })
                        .to_string(),
                    ),
                    None if missing_status == 401 => (
                        401,
                        json!({
                            "kind": "Status",
                            "apiVersion": "v1",
                            "status": "Failure",
                            "reason": "Unauthorized",
                            "message": "Unauthorized",
                            "code": 401
                        })
                        .to_string(),
                    ),
                    None => (
                        404,
                        json!({
                            "kind": "Status",
                            "apiVersion": "v1",
                            "status": "Failure",
                            "reason": "NotFound",
                            "message": format!("pods \"{pod_name}\" not found"),
                            "code": 404
                        })
                        .to_string(),
                    ),
                };
                let frames = stream::iter(vec![Ok::<_, std::io::Error>(Frame::data(Bytes::from(
                    body.into_bytes(),
                )))])
                .boxed();
                return Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(http_body_util::StreamBody::new(frames))
                        .unwrap(),
                );
            }
            let frames = if is_watch {
                stream::pending::<Result<Frame<Bytes>, std::io::Error>>().boxed()
            } else {
                let body = json!({
                    "apiVersion": "v1",
                    "kind": "List",
                    "metadata": {"resourceVersion": "1"},
                    "items": []
                })
                .to_string();
                stream::iter(vec![Ok::<_, std::io::Error>(Frame::data(Bytes::from(
                    body.into_bytes(),
                )))])
                .boxed()
            };
            Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(http_body_util::StreamBody::new(frames))
                    .unwrap(),
            )
        }
    });
    (kube::Client::new(service, "default"), hits)
}

fn app_with_real_pf(cluster: Cluster) -> (App, Receiver<Msg>) {
    let (tx, rx) = mpsc::channel(1024);
    let mut app = App::new(cluster, tx);
    app.update_fetcher = |_force| Box::pin(async { Err("no network in tests".to_string()) });
    app.helm_runner = std::sync::Arc::new(|_argv| Box::pin(async { Ok(()) }));
    (app, rx)
}

fn apply_ready_pod(app: &mut App, name: &str, port: u16) {
    apply(
        app,
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": name,
                "namespace": "default",
                "resourceVersion": "1"
            },
            "spec": {
                "containers": [{
                    "name": "app",
                    "ports": [{"containerPort": port}]
                }]
            },
            "status": {
                "phase": "Running",
                "conditions": [{"type": "Ready", "status": "True"}]
            }
        }),
    );
}

fn start_custom_port_forward_via_keys(app: &mut App, remote_port: u16) {
    for _ in 0..5 {
        let local_port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        app.table_state.select(Some(0));
        app.handle_key(press(KeyCode::Char('f'))).unwrap();
        assert_eq!(app.mode, Mode::PortForwardPicker);
        while app
            .pf_picker_state
            .selected()
            .and_then(|i| app.pf_picker_items.get(i))
            .is_some_and(|item| item != "Custom…")
        {
            app.handle_key(press(KeyCode::Down)).unwrap();
        }
        app.handle_key(press(KeyCode::Enter)).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_prompt(app, &remote_port.to_string());
        app.handle_key(press(KeyCode::Enter)).unwrap();
        assert_eq!(app.mode, Mode::Prompt);
        type_prompt(app, &local_port.to_string());
        app.handle_key(press(KeyCode::Enter)).unwrap();
        if app.mode == Mode::Table && !app.port_forwards.is_empty() {
            return;
        }
        while app.mode != Mode::Table {
            app.handle_key(press(KeyCode::Esc)).unwrap();
        }
    }
    panic!(
        "failed to start port-forward via keys: mode={:?} flash={:?}",
        app.mode, app.flash
    );
}

async fn wait_port_forward_state(
    app: &mut App,
    rx: &mut Receiver<Msg>,
) -> crate::k8s::portforward::ForwardState {
    use crate::k8s::portforward::ForwardState;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = app.port_forwards[0].state();
            if !matches!(state, ForwardState::Connecting) {
                return state;
            }
            let msg = rx.recv().await.expect("channel open");
            let is_pf = matches!(msg, Msg::PortForwardUpdate);
            app.handle_msg(msg);
            if is_pf {
                let state = app.port_forwards[0].state();
                if !matches!(state, ForwardState::Connecting) {
                    return state;
                }
            }
        }
    })
    .await
    .expect("port-forward did not transition out of Connecting")
}

#[tokio::test]
async fn port_forward_after_context_switch_uses_new_cluster_client() {
    use crate::k8s::portforward::ForwardState;

    let (client_a, hits_a) = pod_lookup_client("argocd-server-0", None, 404);
    let mut cluster_a = Cluster::fake_with_context("cluster-a");
    cluster_a.client = client_a;
    let (mut app, mut rx) = app_with_real_pf(cluster_a);
    assert_eq!(app.pf_client.receiver_count(), 0);

    let (client_b, hits_b) = pod_lookup_client("argocd-server-0", Some(8080), 404);
    let mut cluster_b = Cluster::fake_with_context("cluster-b");
    cluster_b.client = client_b;
    app.handle_msg(Msg::ContextSwitched {
        generation: app.generation,
        name: "cluster-b".into(),
        result: Ok(Box::new(cluster_b)),
    });
    assert_eq!(app.cluster.context, "cluster-b");

    apply_ready_pod(&mut app, "argocd-server-0", 8080);
    start_custom_port_forward_via_keys(&mut app, 8080);

    let state = wait_port_forward_state(&mut app, &mut rx).await;
    let a_count = hits_a.load(Ordering::SeqCst);
    let b_count = hits_b.load(Ordering::SeqCst);
    app.stop_all_port_forwards();

    assert_eq!(
        state,
        ForwardState::Active {
            pod: "argocd-server-0".into(),
            remote_port: 8080,
        },
        "expected active forward on cluster-b (cluster_a_hits={a_count}, cluster_b_hits={b_count})"
    );
    assert!(b_count > 0, "expected pod lookup on cluster-b");
    assert_eq!(
        a_count, 0,
        "cluster-a must not receive lookups after switch"
    );
}

#[tokio::test]
async fn context_switch_keeps_pre_switch_port_forward_receiver_on_previous_cluster() {
    use crate::k8s::portforward::{
        ForwardState, ForwardTarget, KubeBackend, PortForwardBackend, RemotePort,
    };

    let (client_a, hits_a) = pod_lookup_client("argocd-server-0", None, 404);
    let mut cluster_a = Cluster::fake_with_context("cluster-a");
    cluster_a.client = client_a;
    let (mut app, mut rx) = app_with_real_pf(cluster_a);
    let pre_switch_rx = app.pf_client.subscribe();

    let (client_b, hits_b) = pod_lookup_client("argocd-server-0", Some(8080), 404);
    let mut cluster_b = Cluster::fake_with_context("cluster-b");
    cluster_b.client = client_b;
    app.handle_msg(Msg::ContextSwitched {
        generation: app.generation,
        name: "cluster-b".into(),
        result: Ok(Box::new(cluster_b)),
    });

    apply_ready_pod(&mut app, "argocd-server-0", 8080);
    start_custom_port_forward_via_keys(&mut app, 8080);
    let state = wait_port_forward_state(&mut app, &mut rx).await;
    let a_before_old_resolve = hits_a.load(Ordering::SeqCst);
    let b_after_new_forward = hits_b.load(Ordering::SeqCst);
    app.stop_all_port_forwards();

    assert_eq!(
        state,
        ForwardState::Active {
            pod: "argocd-server-0".into(),
            remote_port: 8080,
        }
    );
    assert_eq!(a_before_old_resolve, 0);
    assert!(b_after_new_forward > 0);

    let old_backend = KubeBackend::from_watch(pre_switch_rx);
    let old_resolve = old_backend
        .resolve(
            "default",
            &ForwardTarget::Pod("argocd-server-0".into()),
            &RemotePort::Number(8080),
            None,
        )
        .await;
    assert!(
        old_resolve.is_err(),
        "pre-switch receiver must stay pinned to cluster-a (404), got {old_resolve:?}"
    );
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), b_after_new_forward);
}

#[tokio::test]
async fn port_forward_after_credential_renewal_updates_with_and_without_active_receivers() {
    use crate::k8s::portforward::{
        ForwardState, ForwardTarget, KubeBackend, PortForwardBackend, RemotePort,
    };

    let now = Timestamp::now();
    let expired = now - SignedDuration::from_hours(1);
    let (old_client, old_hits) = pod_lookup_client("api-0", None, 401);
    let mut cluster = Cluster::fake();
    cluster.client = old_client.with_valid_until(Some(expired));
    let mut exec_cfg = kube::Config::new("https://127.0.0.1:6443".parse().unwrap());
    #[cfg(windows)]
    let exec = json!({
        "apiVersion": "client.authentication.k8s.io/v1",
        "command": "cmd",
        "args": ["/C", "echo login expired 1>&2 & exit /B 1"],
        "interactiveMode": "Never"
    });
    #[cfg(not(windows))]
    let exec = json!({
        "apiVersion": "client.authentication.k8s.io/v1",
        "command": "sh",
        "args": ["-c", "echo 'login expired' >&2; exit 1"],
        "interactiveMode": "Never"
    });
    exec_cfg.auth_info.exec = Some(serde_json::from_value(exec).unwrap());
    cluster.keep_credential_source(exec_cfg, b"installed-cert");

    let (mut app, mut rx) = app_with_real_pf(cluster);
    app.switch_kind("pods");
    assert_eq!(app.pf_client.receiver_count(), 0);

    let mono = Instant::now();
    app.renew_credentials_with(now, mono);
    let attempt = app.credential_attempt.expect("renewal started");

    let (first_client, first_hits) = pod_lookup_client("api-0", Some(8080), 401);
    let first_expiry = now + SignedDuration::from_secs(20);
    app.apply_renewed_credentials_at(
        attempt,
        Ok(Box::new(ExecClient::new(
            first_client.with_valid_until(Some(first_expiry)),
            b"renewed-cert-1",
        ))),
        now,
        mono,
    );

    apply_ready_pod(&mut app, "api-0", 8080);
    start_custom_port_forward_via_keys(&mut app, 8080);
    let state = wait_port_forward_state(&mut app, &mut rx).await;
    let old_count = old_hits.load(Ordering::SeqCst);
    let first_count = first_hits.load(Ordering::SeqCst);
    app.stop_all_port_forwards();

    assert_eq!(
        state,
        ForwardState::Active {
            pod: "api-0".into(),
            remote_port: 8080,
        },
        "expected active forward after renewal (old_hits={old_count}, first_hits={first_count})"
    );
    assert!(first_count > 0, "expected pod lookup on renewed client");
    assert_eq!(old_count, 0, "expired client must not receive lookups");

    let existing_rx = app.pf_client.subscribe();
    let now2 = now + SignedDuration::from_secs(25);
    let mono2 = mono + Duration::from_secs(31);
    app.renew_credentials_with(now2, mono2);
    let attempt2 = app.credential_attempt.expect("second renewal started");
    let (second_client, second_hits) = pod_lookup_client("api-0", Some(8080), 401);
    let second_expiry = now2 + SignedDuration::from_hours(2);
    app.apply_renewed_credentials_at(
        attempt2,
        Ok(Box::new(ExecClient::new(
            second_client.with_valid_until(Some(second_expiry)),
            b"renewed-cert-2",
        ))),
        now2,
        mono2,
    );

    let first_before = first_hits.load(Ordering::SeqCst);
    let resolved = KubeBackend::from_watch(existing_rx)
        .resolve(
            "default",
            &ForwardTarget::Pod("api-0".into()),
            &RemotePort::Number(8080),
            None,
        )
        .await
        .expect("existing receiver should resolve via second renewed client");
    assert_eq!(resolved.pod_name, "api-0");
    assert_eq!(resolved.container_port, 8080);
    assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    assert_eq!(first_hits.load(Ordering::SeqCst), first_before);
}
