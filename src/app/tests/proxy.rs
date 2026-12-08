use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn read_headers(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<String> {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(stream.read_u8().await.ok()?);
        assert!(bytes.len() < 16384);
    }
    String::from_utf8(bytes).ok()
}

async fn read_request(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<String> {
    let headers = read_headers(stream).await?;
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        stream.read_exact(&mut body).await.ok()?;
    }
    Some(headers)
}

fn has_proxy_authorization(request: &str) -> bool {
    request.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(k, _)| k.eq_ignore_ascii_case("proxy-authorization"))
    })
}

#[test]
fn proxy_exclusions_apply_on_startup_and_context_switch() {
    const CHILD: &str = "SOFKA_TEST_PROXY_CONNECTION";
    if let Ok(phase) = std::env::var(CHILD) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let (mut app, mut rx) = test_app();
            if phase == "startup" {
                app.cluster = Cluster::connect(false, false)
                    .await
                    .expect("connect at startup");
                app.kind = app.cluster.resolve("pods");
                app.kind_plural = "pods".into();
                app.handle_key(press(KeyCode::Char('r'))).unwrap();
            } else {
                type_resource_query(&mut app, "pods --context target");
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let msg = rx.recv().await.expect("context result");
                        let switched = matches!(&msg, Msg::ContextSwitched { .. });
                        if let Msg::ContextSwitched { result, .. } = &msg {
                            assert!(
                                result.is_ok(),
                                "context connection failed: {:?}",
                                result.as_ref().err()
                            );
                        }
                        app.handle_msg(msg);
                        if switched {
                            break;
                        }
                    }
                })
                .await
                .expect("context switch timeout");
                assert_eq!(app.cluster.context, "target");
            }
            sync_selector_view(&mut app, &mut rx).await;
            assert_eq!(row_names(&app), ["direct-pod"]);
            app.handle_key(press(KeyCode::Char('q'))).unwrap();
        });
        return;
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let certificate = include_bytes!("../../../tests/fixtures/tls/proxy-ca.pem");
        let tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(certificate).unwrap()],
                PrivateKeyDer::from_pem_slice(include_bytes!(
                    "../../../tests/fixtures/tls/server.key"
                ))
                .unwrap(),
            )
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let api = tokio::spawn(async move {
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                connections.spawn(async move {
                    let Ok(mut stream) = acceptor.accept(socket).await else { return };
                    let Some(request) = read_headers(&mut stream).await else { return };
                    let path = request.split_whitespace().nth(1).unwrap();
                    let body = match path {
                        "/apis" => json!({"kind":"APIGroupList", "apiVersion":"v1", "groups":[]}),
                        "/api" => json!({"kind":"APIVersions", "apiVersion":"v1", "versions":["v1"], "serverAddressByClientCIDRs":[]}),
                        "/api/v1" => json!({"kind":"APIResourceList", "apiVersion":"v1", "groupVersion":"v1", "resources":[{"name":"pods", "singularName":"pod", "namespaced":true, "kind":"Pod", "verbs":["get","list","watch"]}]}),
                        "/version" => json!({"major":"1", "minor":"35", "gitVersion":"v1.35.0", "gitCommit":"", "gitTreeState":"clean", "buildDate":"", "goVersion":"", "compiler":"", "platform":"linux/amd64"}),
                        _ if path.contains("/pods?") => {
                            let body = concat!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                                "{\"type\":\"ADDED\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"direct-pod\",\"namespace\":\"default\",\"resourceVersion\":\"1\"}}}\n",
                                "{\"type\":\"BOOKMARK\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"resourceVersion\":\"1\",\"annotations\":{\"k8s.io/initial-events-end\":\"true\"}}}}\n",
                            );
                            let _ = stream.write_all(body.as_bytes()).await;
                            std::future::pending::<()>().await;
                            return;
                        }
                        _ => {
                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                            return;
                        }
                    }.to_string();
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", listener.local_addr().unwrap());
        let proxy_connections = Arc::new(AtomicUsize::new(0));
        let seen = proxy_connections.clone();
        let proxy = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                seen.fetch_add(1, Ordering::SeqCst);
                connections.spawn(async move {
                    let Some(request) = read_headers(&mut socket).await else {
                        return;
                    };
                    assert!(
                        request.starts_with(&format!("CONNECT {address} ")),
                        "{request}"
                    );
                    let mut upstream = tokio::net::TcpStream::connect(address).await.unwrap();
                    socket
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut socket, &mut upstream).await;
                });
            }
        });
        let directory = std::env::temp_dir().join(format!(
            "sofka-no-proxy-{}-{}",
            std::process::id(),
            address.port()
        ));
        std::fs::create_dir(&directory).unwrap();
        let config_path = directory.join("kubeconfig");
        let proxy_only = proxy_url.trim_start_matches("http://");
        for (upper, lower, explicit, use_proxy) in [
            (Some("127.0.0.1"), None, false, false),
            (None, Some("127.0.0.1"), false, false),
            (Some(""), Some("127.0.0.1"), false, false),
            (Some(" \t\n"), Some("127.0.0.1"), false, false),
            (Some(" \t"), Some("\n "), false, true),
            (Some("unmatched.invalid"), Some("127.0.0.1"), false, true),
            (Some("*"), None, false, false),
            (Some("127.0.0.0/8"), None, false, false),
            (Some("127.0.0.1,"), None, false, false),
            (Some("<local>,,127.0.0.1"), None, false, false),
            (Some("<local>,"), Some("127.0.0.1"), false, true),
            (Some(proxy_only), None, false, true),
            (Some(proxy_only), None, true, true),
            (None, None, false, true),
            (Some("*"), None, true, true),
        ] {
            if cfg!(windows) && upper.is_some() && lower.is_some() {
                continue;
            }
            for phase in ["startup", "context"] {
                let mut cluster =
                    json!({"server":format!("https://{address}"), "tls-server-name":"localhost"});
                if phase == "startup" {
                    cluster["insecure-skip-tls-verify"] = true.into();
                } else {
                    cluster["certificate-authority-data"] = STANDARD.encode(certificate).into();
                }
                let mut other = cluster.clone();
                if explicit {
                    cluster["proxy-url"] = proxy_url.clone().into();
                }
                if !explicit {
                    other["proxy-url"] = proxy_url.clone().into();
                }
                let document = json!({
                    "apiVersion":"v1", "kind":"Config", "current-context":"startup",
                    "clusters":[{"name":"selected", "cluster":cluster}, {"name":"other", "cluster":other}],
                    "contexts":[
                        {"name":"startup", "context":{"cluster":if phase == "startup" {"selected"} else {"other"}}},
                        {"name":"target", "context":{"cluster":"selected"}}
                    ]
                });
                std::fs::write(&config_path, document.to_string()).unwrap();
                let before = proxy_connections.load(Ordering::SeqCst);
                let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "app::tests::proxy::proxy_exclusions_apply_on_startup_and_context_switch",
                        "--test-threads=1",
                        "--nocapture",
                    ])
                    .env(CHILD, phase)
                    .env("KUBECONFIG", &config_path)
                    .env_remove("HTTPS_PROXY")
                    .env_remove("https_proxy")
                    .env_remove("NO_PROXY")
                    .env_remove("no_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("http_proxy")
                    .env_remove("ALL_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("KUBE_RS_DEBUG_IMPERSONATE_USER")
                    .env_remove("KUBE_RS_DEBUG_IMPERSONATE_GROUP")
                    .env_remove("KUBE_RS_DEBUG_OVERRIDE_URL")
                    .env(
                        if phase == "startup" {
                            "HTTPS_PROXY"
                        } else {
                            "https_proxy"
                        },
                        &proxy_url,
                    )
                    .kill_on_drop(true);
                if let Some(value) = upper {
                    command.env("NO_PROXY", value);
                }
                if let Some(value) = lower {
                    command.env("no_proxy", value);
                }
                let output = tokio::time::timeout(Duration::from_secs(15), command.output())
                    .await
                    .expect("child timeout")
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{phase}, {upper:?}, {lower:?}, explicit={explicit}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    proxy_connections.load(Ordering::SeqCst) > before,
                    use_proxy,
                    "{phase}, {upper:?}, {lower:?}, explicit={explicit}"
                );
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
        proxy.abort();
        api.abort();
    });
}

#[test]
fn explicit_provider_urls_honor_https_proxy_and_no_proxy() {
    const CHILD: &str = "SOFKA_TEST_PROVIDER_PROXY_KIND";
    const URL_ENV: &str = "SOFKA_TEST_PROVIDER_PROXY_URL";
    if let Ok(kind) = std::env::var(CHILD) {
        let url = std::env::var(URL_ENV).expect("provider URL env");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let (mut app, mut rx) = test_app();
            match kind.as_str() {
                "logs" => {
                    let cfg = crate::config::LogProviderConfig {
                        kind: "loki".into(),
                        url,
                        ..Default::default()
                    };
                    let (provider, warnings) = crate::providers::compile(Some(&cfg));
                    assert!(warnings.is_empty(), "{warnings:?}");
                    app.log_backend =
                        LogBackendState::Stream(Box::new(provider.expect("loki provider")));
                    app.switch_kind("pods");
                    apply(
                        &mut app,
                        json!({
                            "apiVersion": "v1",
                            "kind": "Pod",
                            "metadata": {"name": "api-1", "namespace": "prod"},
                            "spec": {"containers": [{"name": "app"}]}
                        }),
                    );
                    app.table_state.select(Some(0));
                    app.handle_key(press(KeyCode::Char('L'))).unwrap();
                    assert_eq!(app.mode, Mode::Logs);
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while let Some(msg) = rx.recv().await {
                            let got_lines =
                                matches!(&msg, Msg::LogLines { lines, .. } if !lines.is_empty());
                            app.handle_msg(msg);
                            if got_lines {
                                return;
                            }
                        }
                        panic!("log channel closed before receiving lines: {}", app.flash);
                    })
                    .await
                    .expect("provider logs did not arrive");
                    assert!(
                        app.logs
                            .view
                            .lines
                            .iter()
                            .any(|line| line.contains("proxied-loki-line")),
                        "unexpected lines: {:?}, flash: {}",
                        app.logs.view.lines,
                        app.flash
                    );
                }
                "metrics" => {
                    let cfg = crate::config::MetricsProviderConfig {
                        kind: "prometheus".into(),
                        url,
                        ..Default::default()
                    };
                    let (provider, warnings) = crate::providers::compile_metrics(Some(&cfg));
                    assert!(warnings.is_empty(), "{warnings:?}");
                    app.metrics_backend = MetricsBackendState::Configured(Box::new(
                        provider.expect("prometheus provider"),
                    ));
                    app.switch_kind("pods");
                    apply(
                        &mut app,
                        json!({
                            "apiVersion": "v1",
                            "kind": "Pod",
                            "metadata": {"name": "api-1", "namespace": "prod"},
                            "spec": {"containers": [{
                                "name": "app",
                                "resources": {"requests": {"cpu": "500m", "memory": "64Mi"}}
                            }]}
                        }),
                    );
                    app.table_state.select(Some(0));
                    app.handle_key(press(KeyCode::Char(':'))).unwrap();
                    for c in "rightsize".chars() {
                        app.handle_key(press(KeyCode::Char(c))).unwrap();
                    }
                    app.handle_key(press(KeyCode::Enter)).unwrap();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while let Some(msg) = rx.recv().await {
                            if let Msg::Detail { warn, lines, .. } = &msg {
                                assert!(
                                    warn.is_none(),
                                    "rightsize reported warning: {warn:?}, lines: {lines:?}"
                                );
                                assert!(
                                    lines.iter().any(|line| line.contains("P50 250m")),
                                    "expected computed 250m CPU in report: {lines:?}"
                                );
                                app.handle_msg(msg);
                                return;
                            }
                        }
                        panic!("rightsize channel closed: {}", app.flash);
                    })
                    .await
                    .expect("rightsize report did not finish");
                    assert_eq!(app.mode, Mode::Detail, "flash: {}", app.flash);
                }
                other => panic!("unexpected child kind: {other}"),
            }
            app.handle_key(press(KeyCode::Char('q'))).unwrap();
        });
        return;
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![
                    CertificateDer::from_pem_slice(include_bytes!(
                        "../../../tests/fixtures/tls/server.pem"
                    ))
                    .unwrap(),
                ],
                PrivateKeyDer::from_pem_slice(include_bytes!(
                    "../../../tests/fixtures/tls/server.key"
                ))
                .unwrap(),
            )
            .unwrap();
        let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend_listener.local_addr().unwrap();
        let backend = tokio::spawn(async move {
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (socket, _) = backend_listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                connections.spawn(async move {
                    let Ok(mut stream) = acceptor.accept(socket).await else {
                        return;
                    };
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    let path = request.split_whitespace().nth(1).unwrap_or("");
                    let body = if path.starts_with("/loki/api/v1/labels") {
                        json!({"status": "success", "data": ["namespace", "pod", "container"]})
                            .to_string()
                    } else if path.starts_with("/loki/api/v1/query_range") {
                        json!({
                            "status": "success",
                            "data": {
                                "resultType": "streams",
                                "result": [{
                                    "stream": {"namespace": "prod", "pod": "api-1", "container": "app"},
                                    "values": [["1700000000000000000", "proxied-loki-line"]]
                                }]
                            }
                        })
                        .to_string()
                    } else if path == "/api/v1/query" {
                        json!({
                            "status": "success",
                            "data": {
                                "resultType": "vector",
                                "result": [{"metric": {}, "value": [1, "250"]}]
                            }
                        })
                        .to_string()
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        let _ = stream.shutdown().await;
                        return;
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
        let proxy_connections = Arc::new(AtomicUsize::new(0));
        let seen = proxy_connections.clone();
        let expected_target = format!("localhost:{}", backend_addr.port());
        let proxy = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = proxy_listener.accept().await.unwrap();
                seen.fetch_add(1, Ordering::SeqCst);
                let expected_target = expected_target.clone();
                connections.spawn(async move {
                    let Some(request) = read_headers(&mut socket).await else {
                        return;
                    };
                    assert!(
                        request.starts_with(&format!("CONNECT {expected_target} ")),
                        "unexpected CONNECT request: {request}"
                    );
                    let mut upstream = tokio::net::TcpStream::connect(backend_addr).await.unwrap();
                    socket
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut socket, &mut upstream).await;
                });
            }
        });

        let provider_url = format!("https://localhost:{}", backend_addr.port());
        for kind in ["logs", "metrics"] {
            for (no_proxy, expect_proxy) in [
                (Some("api.cluster.invalid"), true),
                (Some("localhost"), false),
                (None, true),
            ] {
                let before = proxy_connections.load(Ordering::SeqCst);
                let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "app::tests::proxy::explicit_provider_urls_honor_https_proxy_and_no_proxy",
                        "--test-threads=1",
                        "--nocapture",
                    ])
                    .env(CHILD, kind)
                    .env(URL_ENV, &provider_url)
                    .env(
                        "SSL_CERT_FILE",
                        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/ca.pem"),
                    )
                    .env_remove("SSL_CERT_DIR")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("https_proxy")
                    .env_remove("HTTP_PROXY")
                    .env_remove("http_proxy")
                    .env_remove("ALL_PROXY")
                    .env_remove("all_proxy")
                    .env_remove("NO_PROXY")
                    .env_remove("no_proxy")
                    .env("HTTPS_PROXY", &proxy_url)
                    .kill_on_drop(true);
                if let Some(value) = no_proxy {
                    command.env("NO_PROXY", value);
                }
                let output = tokio::time::timeout(Duration::from_secs(15), command.output())
                    .await
                    .expect("child timeout")
                    .unwrap();
                assert!(
                    output.status.success(),
                    "kind={kind}, no_proxy={no_proxy:?}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    proxy_connections.load(Ordering::SeqCst) > before,
                    expect_proxy,
                    "kind={kind}, no_proxy={no_proxy:?}"
                );
            }
        }

        proxy.abort();
        backend.abort();
    });
}

#[test]
fn explicit_provider_urls_honor_http_forward_proxy_and_auth() {
    const CHILD: &str = "SOFKA_TEST_HTTP_FORWARD_PROXY_CASE";
    const URL_ENV: &str = "SOFKA_TEST_HTTP_FORWARD_PROXY_URL";
    if let Ok(case) = std::env::var(CHILD) {
        let url = std::env::var(URL_ENV).expect("provider URL env");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let (mut app, mut rx) = test_app();
            match case.as_str() {
                "logs-proxied" | "logs-bypassed" => {
                    let mut headers = std::collections::HashMap::new();
                    headers.insert("Authorization".into(), "Bearer origin-token".into());
                    let cfg = crate::config::LogProviderConfig {
                        kind: "victorialogs".into(),
                        url,
                        headers,
                        ..Default::default()
                    };
                    let (provider, warnings) = crate::providers::compile(Some(&cfg));
                    assert!(warnings.is_empty(), "{warnings:?}");
                    app.log_backend =
                        LogBackendState::Stream(Box::new(provider.expect("vlogs provider")));
                    app.switch_kind("pods");
                    apply(
                        &mut app,
                        json!({
                            "apiVersion": "v1",
                            "kind": "Pod",
                            "metadata": {"name": "api-1", "namespace": "prod"},
                            "spec": {"containers": [{"name": "app"}]}
                        }),
                    );
                    app.table_state.select(Some(0));
                    app.handle_key(press(KeyCode::Char('L'))).unwrap();
                    assert_eq!(app.mode, Mode::Logs);
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while let Some(msg) = rx.recv().await {
                            let got_lines =
                                matches!(&msg, Msg::LogLines { lines, .. } if !lines.is_empty());
                            app.handle_msg(msg);
                            if got_lines {
                                return;
                            }
                        }
                        panic!("vlogs channel closed: {}", app.flash);
                    })
                    .await
                    .expect("vlogs lines did not arrive");
                    assert!(
                        app.logs
                            .view
                            .lines
                            .iter()
                            .any(|line| line.contains("vlogs-http-line")),
                        "unexpected lines: {:?}",
                        app.logs.view.lines
                    );
                }
                "metrics-proxied" => {
                    let cfg = crate::config::MetricsProviderConfig {
                        kind: "prometheus".into(),
                        url,
                        ..Default::default()
                    };
                    let (provider, warnings) = crate::providers::compile_metrics(Some(&cfg));
                    assert!(warnings.is_empty(), "{warnings:?}");
                    app.metrics_backend = MetricsBackendState::Configured(Box::new(
                        provider.expect("prometheus provider"),
                    ));
                    app.switch_kind("pods");
                    apply(
                        &mut app,
                        json!({
                            "apiVersion": "v1",
                            "kind": "Pod",
                            "metadata": {"name": "api-1", "namespace": "prod"},
                            "spec": {"containers": [{
                                "name": "app",
                                "resources": {"requests": {"cpu": "500m", "memory": "64Mi"}}
                            }]}
                        }),
                    );
                    app.table_state.select(Some(0));
                    app.handle_key(press(KeyCode::Char(':'))).unwrap();
                    for c in "rightsize".chars() {
                        app.handle_key(press(KeyCode::Char(c))).unwrap();
                    }
                    app.handle_key(press(KeyCode::Enter)).unwrap();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while let Some(msg) = rx.recv().await {
                            if let Msg::Detail { warn, lines, .. } = &msg {
                                assert!(
                                    warn.is_none(),
                                    "rightsize reported warning: {warn:?}, lines: {lines:?}"
                                );
                                assert!(
                                    lines.iter().any(|line| line.contains("P50 500m")),
                                    "expected computed 500m CPU in report: {lines:?}"
                                );
                                app.handle_msg(msg);
                                return;
                            }
                        }
                        panic!("rightsize channel closed: {}", app.flash);
                    })
                    .await
                    .expect("rightsize report did not finish");
                    assert_eq!(app.mode, Mode::Detail, "flash: {}", app.flash);
                }
                other => panic!("unexpected case: {other}"),
            }
            app.handle_key(press(KeyCode::Char('q'))).unwrap();
        });
        return;
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let want_proxy_auth = format!("Basic {}", STANDARD.encode("alice:pa@ss"));
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!(
            "http://alice:pa%40ss@{}",
            proxy_listener.local_addr().unwrap()
        );
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let seen_proxy = proxy_hits.clone();
        let auth_check = want_proxy_auth.clone();
        let proxy = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = proxy_listener.accept().await.unwrap();
                seen_proxy.fetch_add(1, Ordering::SeqCst);
                let auth_check = auth_check.clone();
                connections.spawn(async move {
                    let Some(request) = read_request(&mut socket).await else {
                        return;
                    };
                    let target = request.split_whitespace().nth(1).unwrap_or("");
                    assert!(
                        target.starts_with("http://provider.example.invalid/"),
                        "expected absolute-form forward-proxy target, got: {request}"
                    );
                    let proxy_auth = request.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("proxy-authorization")
                            .then(|| value.trim())
                    });
                    assert_eq!(proxy_auth, Some(auth_check.as_str()), "{request}");

                    let body = if target.ends_with("/select/logsql/stream_field_names") {
                        json!({"values": [
                            {"value": "kubernetes.pod_namespace"},
                            {"value": "kubernetes.pod_name"},
                            {"value": "kubernetes.container_name"}
                        ]})
                        .to_string()
                    } else if target.ends_with("/select/logsql/query") {
                        assert!(
                            request.lines().any(|line| {
                                line.split_once(':').is_some_and(|(k, v)| {
                                    k.eq_ignore_ascii_case("authorization")
                                        && v.trim() == "Bearer origin-token"
                                })
                            }),
                            "missing origin Authorization header: {request}"
                        );
                        json!({
                            "_time": "2026-01-01T00:00:00Z",
                            "_msg": "vlogs-http-line",
                            "kubernetes.pod_name": "api-1",
                            "kubernetes.container_name": "app"
                        })
                        .to_string()
                    } else if target.ends_with("/select/logsql/tail") {
                        let _ = socket
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n")
                            .await;
                        std::future::pending::<()>().await;
                        return;
                    } else if target.ends_with("/api/v1/query") {
                        json!({
                            "status": "success",
                            "data": {
                                "resultType": "vector",
                                "result": [{"metric": {}, "value": [1, "500"]}]
                            }
                        })
                        .to_string()
                    } else {
                        panic!("unexpected forward-proxy target: {target}");
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let direct_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_url = format!("http://{}", direct_listener.local_addr().unwrap());
        let direct = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = direct_listener.accept().await.unwrap();
                connections.spawn(async move {
                    let Some(request) = read_request(&mut socket).await else {
                        return;
                    };
                    assert!(
                        !has_proxy_authorization(&request),
                        "Proxy-Authorization leaked to direct backend: {request}"
                    );
                    let path = request.split_whitespace().nth(1).unwrap_or("");
                    assert!(path.starts_with('/'), "expected origin-form path: {request}");
                    let body = if path == "/select/logsql/stream_field_names" {
                        json!({"values": [
                            {"value": "kubernetes.pod_namespace"},
                            {"value": "kubernetes.pod_name"},
                            {"value": "kubernetes.container_name"}
                        ]})
                        .to_string()
                    } else if path == "/select/logsql/query" {
                        json!({
                            "_time": "2026-01-01T00:00:00Z",
                            "_msg": "vlogs-http-line",
                            "kubernetes.pod_name": "api-1",
                            "kubernetes.container_name": "app"
                        })
                        .to_string()
                    } else if path == "/select/logsql/tail" {
                        let _ = socket
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n")
                            .await;
                        std::future::pending::<()>().await;
                        return;
                    } else {
                        panic!("unexpected direct path: {path}");
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        for (case, url, no_proxy, expect_proxy) in [
            ("logs-proxied", "http://provider.example.invalid", None, true),
            ("metrics-proxied", "http://provider.example.invalid", None, true),
            ("logs-bypassed", direct_url.as_str(), Some("127.0.0.1"), false),
        ] {
            let before = proxy_hits.load(Ordering::SeqCst);
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "app::tests::proxy::explicit_provider_urls_honor_http_forward_proxy_and_auth",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env(CHILD, case)
                .env(URL_ENV, url)
                .env_remove("HTTPS_PROXY")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("http_proxy")
                .env_remove("ALL_PROXY")
                .env_remove("all_proxy")
                .env_remove("NO_PROXY")
                .env_remove("no_proxy")
                .env("HTTP_PROXY", &proxy_url)
                .kill_on_drop(true);
            if let Some(value) = no_proxy {
                command.env("NO_PROXY", value);
            }
            let output = tokio::time::timeout(Duration::from_secs(15), command.output())
                .await
                .expect("child timeout")
                .unwrap();
            assert!(
                output.status.success(),
                "case={case}:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                proxy_hits.load(Ordering::SeqCst) > before,
                expect_proxy,
                "case={case}"
            );
        }

        proxy.abort();
        direct.abort();
    });
}

#[test]
fn explicit_provider_urls_honor_https_and_socks5_proxies_and_reject_unsupported() {
    const CHILD: &str = "SOFKA_TEST_PROVIDER_PROTO_CASE";
    const URL_ENV: &str = "SOFKA_TEST_PROVIDER_PROTO_URL";
    const SECOND_URL_ENV: &str = "SOFKA_TEST_PROVIDER_PROTO_SECOND_URL";
    if let Ok(case) = std::env::var(CHILD) {
        let url = std::env::var(URL_ENV).expect("provider URL env");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let query_prom = |target: String| async move {
                let cfg = crate::config::MetricsProviderConfig {
                    kind: "prometheus".into(),
                    url: target,
                    ..Default::default()
                };
                let (provider, warnings) = crate::providers::compile_metrics(Some(&cfg));
                assert!(warnings.is_empty(), "{warnings:?}");
                let no_auth = crate::legacy_tls::KubeBearerAuth::unavailable(
                    crate::legacy_tls::BearerAuthUnavailable::None,
                );
                provider.unwrap().query("up", &no_auth).await
            };

            match case.as_str() {
                "https-proxy-https-target"
                | "https-proxy-http-target"
                | "socks5-https-target"
                | "socks5-http-default-port"
                | "socks5-ipv6-literal" => {
                    let val = query_prom(url).await.expect("proxied query should succeed");
                    assert_eq!(val, Some(42.0));
                }
                "mixed-cached-client" => {
                    let second = std::env::var(SECOND_URL_ENV).expect("second URL env");
                    assert_eq!(query_prom(url).await.unwrap(), Some(42.0));
                    assert_eq!(query_prom(second).await.unwrap(), Some(7.0));
                }
                "unsupported-scheme" => {
                    let err = query_prom(url).await.unwrap_err();
                    assert!(
                        err.contains("unsupported proxy protocol"),
                        "expected unsupported proxy protocol error, got: {err}"
                    );
                }
                "malformed-proxy" => {
                    let err = query_prom(url).await.unwrap_err();
                    assert!(
                        err.contains("invalid proxy URL"),
                        "expected invalid proxy URL error, got: {err}"
                    );
                    assert!(!err.contains("alice"), "error leaked username: {err}");
                    assert!(!err.contains("secret"), "error leaked password: {err}");
                }
                other => panic!("unexpected case: {other}"),
            }
        });
        return;
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let make_tls_config = || {
            Arc::new(
                rustls::ServerConfig::builder()
                    .with_no_client_auth()
                    .with_single_cert(
                        vec![
                            CertificateDer::from_pem_slice(include_bytes!(
                                "../../../tests/fixtures/tls/server.pem"
                            ))
                            .unwrap(),
                        ],
                        PrivateKeyDer::from_pem_slice(include_bytes!(
                            "../../../tests/fixtures/tls/server.key"
                        ))
                        .unwrap(),
                    )
                    .unwrap(),
            )
        };

        let tls_backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_backend_addr = tls_backend_listener.local_addr().unwrap();
        let tls_backend_hits = Arc::new(AtomicUsize::new(0));
        let seen_tls_backend = tls_backend_hits.clone();
        let tls_backend_cfg = make_tls_config();
        let tls_backend = tokio::spawn(async move {
            let acceptor = tokio_rustls::TlsAcceptor::from(tls_backend_cfg);
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (socket, _) = tls_backend_listener.accept().await.unwrap();
                seen_tls_backend.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                connections.spawn(async move {
                    let Ok(mut stream) = acceptor.accept(socket).await else {
                        return;
                    };
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    assert!(
                        !has_proxy_authorization(&request),
                        "Proxy-Authorization leaked inside TLS tunnel: {request}"
                    );
                    let body = json!({
                        "status": "success",
                        "data": {"resultType": "vector", "result": [{"metric": {}, "value": [1, "42"]}]}
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let direct_http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_http_url = format!("http://{}", direct_http_listener.local_addr().unwrap());
        let direct_http = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = direct_http_listener.accept().await.unwrap();
                connections.spawn(async move {
                    let Some(request) = read_request(&mut socket).await else {
                        return;
                    };
                    assert!(
                        !has_proxy_authorization(&request),
                        "Proxy-Authorization leaked to bypassed HTTP backend: {request}"
                    );
                    let body = json!({
                        "status": "success",
                        "data": {"resultType": "vector", "result": [{"metric": {}, "value": [1, "7"]}]}
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let want_auth = format!("Basic {}", STANDARD.encode("alice:pa@ss"));
        let https_proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let https_proxy_url = format!(
            "https://alice:pa%40ss@localhost:{}",
            https_proxy_listener.local_addr().unwrap().port()
        );
        let https_proxy_hits = Arc::new(AtomicUsize::new(0));
        let seen_https_proxy = https_proxy_hits.clone();
        let https_proxy_cfg = make_tls_config();
        let https_auth_check = want_auth.clone();
        let https_proxy = tokio::spawn(async move {
            let acceptor = tokio_rustls::TlsAcceptor::from(https_proxy_cfg);
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (socket, _) = https_proxy_listener.accept().await.unwrap();
                seen_https_proxy.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                let auth_check = https_auth_check.clone();
                connections.spawn(async move {
                    let Ok(mut stream) = acceptor.accept(socket).await else {
                        return;
                    };
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    let proxy_auth = request.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("proxy-authorization")
                            .then(|| value.trim())
                    });
                    assert_eq!(proxy_auth, Some(auth_check.as_str()), "{request}");
                    if request.starts_with(&format!("CONNECT localhost:{} ", tls_backend_addr.port()))
                    {
                        stream
                            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                            .await
                            .unwrap();
                        let mut upstream = tokio::net::TcpStream::connect(tls_backend_addr)
                            .await
                            .unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
                    } else if request
                        .starts_with("POST http://provider.example.invalid/api/v1/query ")
                    {
                        let body = json!({
                            "status": "success",
                            "data": {"resultType": "vector", "result": [{"metric": {}, "value": [1, "42"]}]}
                        })
                        .to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    } else {
                        panic!("unexpected HTTPS proxy request: {request}");
                    }
                });
            }
        });

        let socks_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_url = format!(
            "socks5h://alice:secret@{}",
            socks_listener.local_addr().unwrap()
        );
        let socks_targets = Arc::new(std::sync::Mutex::new(Vec::<(u8, Vec<u8>, u16)>::new()));
        let recorded_targets = socks_targets.clone();
        let socks_proxy = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut stream, _) = socks_listener.accept().await.unwrap();
                let recorded_targets = recorded_targets.clone();
                connections.spawn(async move {
                    assert_eq!(stream.read_u8().await.unwrap(), 5);
                    let nmethods = stream.read_u8().await.unwrap() as usize;
                    let mut methods = vec![0u8; nmethods];
                    stream.read_exact(&mut methods).await.unwrap();
                    assert!(methods.contains(&2), "expected RFC 1929 auth method: {methods:?}");
                    stream.write_all(&[5, 2]).await.unwrap();

                    assert_eq!(stream.read_u8().await.unwrap(), 1);
                    let ulen = stream.read_u8().await.unwrap() as usize;
                    let mut user = vec![0u8; ulen];
                    stream.read_exact(&mut user).await.unwrap();
                    let plen = stream.read_u8().await.unwrap() as usize;
                    let mut pass = vec![0u8; plen];
                    stream.read_exact(&mut pass).await.unwrap();
                    assert_eq!(user, b"alice");
                    assert_eq!(pass, b"secret");
                    stream.write_all(&[1, 0]).await.unwrap();

                    let mut header = [0u8; 4];
                    stream.read_exact(&mut header).await.unwrap();
                    assert_eq!(&header[..3], &[5, 1, 0]);
                    let atyp = header[3];
                    let addr_len = match atyp {
                        1 => 4,
                        3 => stream.read_u8().await.unwrap() as usize,
                        4 => 16,
                        other => panic!("unexpected SOCKS atyp: {other}"),
                    };
                    let mut addr_buf = vec![0u8; addr_len];
                    stream.read_exact(&mut addr_buf).await.unwrap();
                    let mut port_buf = [0u8; 2];
                    stream.read_exact(&mut port_buf).await.unwrap();
                    let target_port = u16::from_be_bytes(port_buf);
                    recorded_targets
                        .lock()
                        .unwrap()
                        .push((atyp, addr_buf, target_port));
                    stream
                        .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                        .await
                        .unwrap();

                    if target_port == tls_backend_addr.port() {
                        let mut upstream = tokio::net::TcpStream::connect(tls_backend_addr)
                            .await
                            .unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
                    } else if target_port == 80 {
                        let Some(request) = read_request(&mut stream).await else {
                            return;
                        };
                        assert!(
                            request.starts_with("POST /api/v1/query "),
                            "expected origin-form over SOCKS5: {request}"
                        );
                        assert!(
                            !has_proxy_authorization(&request),
                            "Proxy-Authorization leaked over SOCKS5: {request}"
                        );
                        let body = json!({
                            "status": "success",
                            "data": {"resultType": "vector", "result": [{"metric": {}, "value": [1, "42"]}]}
                        })
                        .to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    } else {
                        panic!("unexpected SOCKS5 target port: {target_port}");
                    }
                });
            }
        });

        let tls_backend_url = format!("https://localhost:{}", tls_backend_addr.port());
        let run_child = |case: &str, url: &str, second: Option<&str>, envs: &[(&str, &str)]| {
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "app::tests::proxy::explicit_provider_urls_honor_https_and_socks5_proxies_and_reject_unsupported",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env(CHILD, case)
                .env(URL_ENV, url)
                .env(
                    "SSL_CERT_FILE",
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/ca.pem"),
                )
                .env_remove("SSL_CERT_DIR")
                .env_remove("HTTPS_PROXY")
                .env_remove("https_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("http_proxy")
                .env_remove("ALL_PROXY")
                .env_remove("all_proxy")
                .env_remove("NO_PROXY")
                .env_remove("no_proxy")
                .kill_on_drop(true);
            if let Some(second) = second {
                command.env(SECOND_URL_ENV, second);
            }
            for (k, v) in envs {
                command.env(k, v);
            }
            command
        };

        for (case, url, second, envs) in [
            (
                "https-proxy-https-target",
                tls_backend_url.as_str(),
                None,
                vec![("HTTPS_PROXY", https_proxy_url.as_str())],
            ),
            (
                "https-proxy-http-target",
                "http://provider.example.invalid",
                None,
                vec![("HTTP_PROXY", https_proxy_url.as_str())],
            ),
            (
                "socks5-https-target",
                tls_backend_url.as_str(),
                None,
                vec![("ALL_PROXY", socks_url.as_str())],
            ),
            (
                "socks5-http-default-port",
                "http://provider.example.invalid",
                None,
                vec![("ALL_PROXY", socks_url.as_str())],
            ),
            (
                "socks5-ipv6-literal",
                "http://[::1]",
                None,
                vec![("ALL_PROXY", socks_url.as_str())],
            ),
            (
                "mixed-cached-client",
                tls_backend_url.as_str(),
                Some(direct_http_url.as_str()),
                vec![
                    ("HTTPS_PROXY", https_proxy_url.as_str()),
                    ("HTTP_PROXY", https_proxy_url.as_str()),
                    ("NO_PROXY", "127.0.0.1"),
                ],
            ),
            (
                "unsupported-scheme",
                tls_backend_url.as_str(),
                None,
                vec![("HTTPS_PROXY", "ftp://127.0.0.1:21")],
            ),
            (
                "malformed-proxy",
                tls_backend_url.as_str(),
                None,
                vec![("HTTPS_PROXY", "http://alice:secret@[bad proxy")],
            ),
        ] {
            let before_https = https_proxy_hits.load(Ordering::SeqCst);
            let before_backend = tls_backend_hits.load(Ordering::SeqCst);
            let output = tokio::time::timeout(
                Duration::from_secs(15),
                run_child(case, url, second, &envs).output(),
            )
            .await
            .expect("child timeout")
            .unwrap();
            assert!(
                output.status.success(),
                "case={case}:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if matches!(
                case,
                "https-proxy-https-target" | "https-proxy-http-target" | "mixed-cached-client"
            ) {
                assert_eq!(
                    https_proxy_hits.load(Ordering::SeqCst) - before_https,
                    1,
                    "expected exactly 1 HTTPS proxy connection for {case}"
                );
            }
            if case == "malformed-proxy" {
                assert_eq!(
                    tls_backend_hits.load(Ordering::SeqCst),
                    before_backend,
                    "malformed HTTPS_PROXY bypassed proxy and contacted backend directly"
                );
            }
        }

        let targets = socks_targets.lock().unwrap().clone();
        assert_eq!(
            targets,
            vec![
                (3, b"localhost".to_vec(), tls_backend_addr.port()),
                (3, b"provider.example.invalid".to_vec(), 80),
                (4, std::net::Ipv6Addr::LOCALHOST.octets().to_vec(), 80),
            ]
        );

        https_proxy.abort();
        socks_proxy.abort();
        tls_backend.abort();
        direct_http.abort();
    });
}

#[tokio::test]
async fn invalid_metrics_provider_url_does_not_fall_back_to_autodiscovery() {
    let (mut app, mut rx) = test_app();
    let cfg: crate::config::Config = toml::from_str(
        r#"
[providers.metrics]
type = "prometheus"
url = "https://alice:secret@metrics.example.com"
"#,
    )
    .unwrap();
    let applied = app.apply_config(
        crate::config::Resolved {
            config: cfg,
            skin_override: None,
            warnings: Vec::new(),
        },
        ConfigApplyMode::Startup,
    );
    assert!(
        applied
            .warnings
            .iter()
            .any(|w| w.contains("[providers.metrics.headers]")),
        "{:?}",
        applied.warnings
    );

    let api_hits = Arc::new(AtomicUsize::new(0));
    let seen = api_hits.clone();
    app.cluster.client = kube::Client::new(
        tower::service_fn(move |_req: http::Request<kube::client::Body>| {
            seen.fetch_add(1, Ordering::SeqCst);
            async {
                Ok::<
                    http::Response<http_body_util::Full<hyper::body::Bytes>>,
                    std::convert::Infallible,
                >(
                    http::Response::builder()
                        .status(500)
                        .body(http_body_util::Full::new(hyper::body::Bytes::new()))
                        .unwrap(),
                )
            }
        }),
        "default",
    );

    app.switch_kind("pods");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "api-1", "namespace": "prod"},
            "spec": {"containers": [{
                "name": "app",
                "resources": {"requests": {"cpu": "500m", "memory": "64Mi"}}
            }]}
        }),
    );
    app.table_state.select(Some(0));

    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    for c in "rightsize".chars() {
        app.handle_key(press(KeyCode::Char(c))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();

    assert_eq!(app.mode, Mode::Table);
    assert!(
        app.flash.contains("[providers.metrics] is invalid"),
        "expected invalid metrics flash, got: {}",
        app.flash
    );
    assert!(!app.flash.contains("alice"), "{}", app.flash);
    assert!(!app.flash.contains("secret"), "{}", app.flash);
    assert!(
        rx.try_recv().is_err(),
        "unexpected background rightsize task"
    );
    assert_eq!(api_hits.load(Ordering::SeqCst), 0);
}
