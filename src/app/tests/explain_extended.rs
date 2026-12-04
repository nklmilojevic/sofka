use super::*;

fn status_error(code: u16, reason: &str, message: &str) -> serde_json::Value {
    json!({
        "kind": "Status",
        "apiVersion": "v1",
        "status": "Failure",
        "code": code,
        "reason": reason,
        "message": message
    })
}

async fn run_explain_with_status(
    app: App,
    rx: Receiver<Msg>,
    plural: &str,
    resource: serde_json::Value,
    read_path: &str,
    replies: Vec<(&str, u16, serde_json::Value)>,
) -> App {
    let (mut app, mut rx, responses, _) = health_report_app_with(app, rx, plural, resource.clone());
    {
        let mut responses = responses.lock().unwrap();
        responses.insert(read_path.into(), (200, resource));
        for (path, code, body) in replies {
            responses.insert(path.into(), (code, body));
        }
    }
    app.handle_key(press(KeyCode::Char('X'))).unwrap();
    assert_eq!(app.mode, Mode::Explain);
    receive_health_report(&mut app, &mut rx, false).await;
    app
}

fn select_finding_and_enter(app: &mut App, needle: &str) {
    let idx = app
        .explain_items
        .iter()
        .position(|f| f.text.contains(needle))
        .unwrap_or_else(|| {
            panic!(
                "finding containing {needle:?} not found in {:?}",
                explain_texts(app)
            )
        });
    app.explain_state.select(Some(idx));
    app.handle_key(press(KeyCode::Enter)).unwrap();
}

#[tokio::test]
async fn explain_service_checks_endpoints_target_port_and_drills_to_pod() {
    let (mut app, rx) = test_app();
    app.cluster
        .register_kind("discovery.k8s.io", "EndpointSlice", "endpointslices", true);
    let svc = json!({
        "apiVersion": "v1", "kind": "Service",
        "metadata": {"name": "api", "namespace": "default", "uid": "svc-uid"},
        "spec": {
            "type": "LoadBalancer",
            "selector": {"app": "api"},
            "ports": [{"name": "http", "port": 80, "targetPort": "http-missing"}]
        }
    });
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": "api-0", "namespace": "default"},
        "spec": {"containers": [{"name": "api", "ports": [{"name": "http", "containerPort": 8080}]}]},
        "status": {
            "phase": "Running",
            "conditions": [{"type": "Ready", "status": "False"}],
            "containerStatuses": [{"name": "api", "ready": false, "state": {"running": {}}}]
        }
    });
    let slice = json!({
        "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
        "metadata": {"name": "api-slice", "namespace": "default"},
        "endpoints": [{"addresses": ["10.0.0.5"], "conditions": {"ready": false}}]
    });
    let mut app = run_explain_with_status(
        app,
        rx,
        "services",
        svc,
        "/api/v1/namespaces/default/services/api",
        vec![
            (
                "/api/v1/namespaces/default/pods?labelSelector=app%3Dapi",
                200,
                json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": [pod]}),
            ),
            (
                "/apis/discovery.k8s.io/v1/namespaces/default/endpointslices?labelSelector=kubernetes.io%2Fservice-name%3Dapi",
                200,
                json!({"apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSliceList", "metadata": {}, "items": [slice]}),
            ),
        ],
    )
    .await;

    let texts = explain_texts(&app);
    assert!(texts[0].contains("Service/api"), "{texts:?}");
    assert!(
        texts
            .iter()
            .any(|t| t.contains("0 ready endpoints (1 not ready)")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("targetPort \"http-missing\"")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("LoadBalancer has no ingress")),
        "{texts:?}"
    );

    select_finding_and_enter(&mut app, "Pod/api-0");
    assert_eq!(app.mode, Mode::Table);
    assert_eq!(app.kind_plural, "pods");
    assert_eq!(app.namespace, "default");
    assert_eq!(app.fields.as_deref(), Some("metadata.name=api-0"));
}

#[tokio::test]
async fn explain_service_reports_rbac_denied_endpoints_as_unknown() {
    let (mut app, rx) = test_app();
    app.cluster
        .register_kind("discovery.k8s.io", "EndpointSlice", "endpointslices", true);
    app.cluster
        .register_kind("", "Endpoints", "endpoints", true);
    let svc = json!({
        "apiVersion": "v1", "kind": "Service",
        "metadata": {"name": "api", "namespace": "default", "uid": "svc-uid"},
        "spec": {"selector": {"app": "api"}}
    });
    let app = run_explain_with_status(
        app,
        rx,
        "services",
        svc,
        "/api/v1/namespaces/default/services/api",
        vec![
            (
                "/api/v1/namespaces/default/pods",
                403,
                status_error(403, "Forbidden", "cannot list pods"),
            ),
            (
                "/apis/discovery.k8s.io/v1/namespaces/default/endpointslices",
                403,
                status_error(403, "Forbidden", "cannot list endpointslices"),
            ),
            (
                "/api/v1/namespaces/default/endpoints/api",
                403,
                status_error(403, "Forbidden", "cannot get endpoints"),
            ),
        ],
    )
    .await;

    let texts = explain_texts(&app);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("endpoints could not be read")),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("forbidden (RBAC)")),
        "{texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("0 ready endpoints")),
        "{texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("matches 0 pods")),
        "{texts:?}"
    );
}

#[tokio::test]
async fn explain_ingress_checks_class_backends_tls_and_drills_to_service_and_secret() {
    let (mut app, rx) = test_app();
    app.cluster
        .register_kind("networking.k8s.io", "Ingress", "ingresses", true);
    app.cluster
        .register_kind("networking.k8s.io", "IngressClass", "ingressclasses", false);
    app.cluster
        .register_kind("discovery.k8s.io", "EndpointSlice", "endpointslices", true);

    let ing = json!({
        "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
        "metadata": {"name": "web", "namespace": "default", "uid": "ing-uid"},
        "spec": {
            "ingressClassName": "nginx",
            "tls": [{"hosts": ["web.example.com"], "secretName": "web-tls"}],
            "rules": [{"host": "web.example.com", "http": {"paths": [{
                "path": "/", "pathType": "Prefix",
                "backend": {"service": {"name": "web-svc", "port": {"number": 8080}}}
            }]}}]
        }
    });
    let svc = json!({
        "apiVersion": "v1", "kind": "Service",
        "metadata": {"name": "web-svc", "namespace": "default"},
        "spec": {"ports": [{"port": 80}]}
    });
    let slice = json!({
        "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
        "metadata": {"name": "web-svc-1", "namespace": "default"},
        "endpoints": [{"addresses": ["10.0.0.1"], "conditions": {"ready": true}}]
    });

    let mut app = run_explain_with_status(
        app,
        rx,
        "ingresses",
        ing,
        "/apis/networking.k8s.io/v1/namespaces/default/ingresses/web",
        vec![
            (
                "/apis/networking.k8s.io/v1/ingressclasses",
                200,
                json!({"apiVersion": "networking.k8s.io/v1", "kind": "IngressClassList", "metadata": {},
                    "items": [{"metadata": {"name": "nginx"}, "spec": {"controller": "k8s.io/ingress-nginx"}}]}),
            ),
            ("/api/v1/namespaces/default/services/web-svc", 200, svc),
            (
                "/apis/discovery.k8s.io/v1/namespaces/default/endpointslices?labelSelector=kubernetes.io%2Fservice-name%3Dweb-svc",
                200,
                json!({"apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSliceList", "metadata": {}, "items": [slice]}),
            ),
            (
                "/api/v1/namespaces/default/secrets/web-tls",
                404,
                status_error(404, "NotFound", "secret not found"),
            ),
        ],
    )
    .await;

    let texts = explain_texts(&app);
    assert!(
        texts.iter().any(|t| t.contains("IngressClass/nginx")),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("Service/web-svc")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("does not expose port 8080")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("TLS Secret/web-tls does not exist")),
        "{texts:?}"
    );

    select_finding_and_enter(&mut app, "Service/web-svc");
    assert_eq!(app.mode, Mode::Table);
    assert_eq!(app.kind_plural, "services");
    assert_eq!(app.fields.as_deref(), Some("metadata.name=web-svc"));
}

#[tokio::test]
async fn explain_ingress_rbac_denied_never_reports_missing() {
    let (mut app, rx) = test_app();
    app.cluster
        .register_kind("networking.k8s.io", "Ingress", "ingresses", true);
    app.cluster
        .register_kind("networking.k8s.io", "IngressClass", "ingressclasses", false);

    let ing = json!({
        "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
        "metadata": {"name": "web", "namespace": "default", "uid": "ing-uid"},
        "spec": {
            "ingressClassName": "nginx",
            "tls": [{"hosts": ["web.example.com"], "secretName": "web-tls"}],
            "rules": [{"http": {"paths": [{
                "path": "/", "pathType": "Prefix",
                "backend": {"service": {"name": "web-svc", "port": {"number": 80}}}
            }]}}]
        }
    });
    let app = run_explain_with_status(
        app,
        rx,
        "ingresses",
        ing,
        "/apis/networking.k8s.io/v1/namespaces/default/ingresses/web",
        vec![
            (
                "/apis/networking.k8s.io/v1/ingressclasses",
                403,
                status_error(403, "Forbidden", "no cluster list"),
            ),
            (
                "/api/v1/namespaces/default/services/web-svc",
                403,
                status_error(403, "Forbidden", "no service get"),
            ),
            (
                "/api/v1/namespaces/default/secrets/web-tls",
                403,
                status_error(403, "Forbidden", "no secret get"),
            ),
        ],
    )
    .await;

    let texts = explain_texts(&app);
    assert!(
        !texts.iter().any(|t| t.contains("does not exist")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("IngressClasses could not be listed")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Service/web-svc could not be read")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("TLS Secret/web-tls could not be read")),
        "{texts:?}"
    );
}

#[tokio::test]
async fn explain_httproute_checks_parents_gateway_backends_and_drills_to_gateway() {
    let (mut app, rx) = test_app();
    app.cluster
        .register_kind("gateway.networking.k8s.io", "HTTPRoute", "httproutes", true);
    app.cluster
        .register_kind("gateway.networking.k8s.io", "Gateway", "gateways", true);
    app.cluster
        .register_kind("discovery.k8s.io", "EndpointSlice", "endpointslices", true);

    let route = json!({
        "apiVersion": "gateway.networking.k8s.io/v1", "kind": "HTTPRoute",
        "metadata": {"name": "api-route", "namespace": "default", "uid": "rt-uid"},
        "spec": {
            "parentRefs": [{"name": "edge", "namespace": "infra"}],
            "rules": [{"backendRefs": [{"name": "api", "port": 8080}]}]
        },
        "status": {
            "parents": [{
                "parentRef": {"name": "edge", "namespace": "infra"},
                "controllerName": "example.io/gw",
                "conditions": [
                    {"type": "Accepted", "status": "True"},
                    {"type": "ResolvedRefs", "status": "False", "reason": "BackendNotFound",
                     "message": "Service api missing"}
                ]
            }]
        }
    });
    let gw = json!({
        "apiVersion": "gateway.networking.k8s.io/v1", "kind": "Gateway",
        "metadata": {"name": "edge", "namespace": "infra"},
        "status": {"conditions": [{"type": "Programmed", "status": "True"}]}
    });

    let mut app = run_explain_with_status(
        app,
        rx,
        "httproutes",
        route,
        "/apis/gateway.networking.k8s.io/v1/namespaces/default/httproutes/api-route",
        vec![
            (
                "/apis/gateway.networking.k8s.io/v1/namespaces/infra/gateways/edge",
                200,
                gw,
            ),
            (
                "/api/v1/namespaces/default/services/api",
                404,
                status_error(404, "NotFound", "service missing"),
            ),
        ],
    )
    .await;

    let texts = explain_texts(&app);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("ResolvedRefs=False: BackendNotFound")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Gateway/infra/edge is Programmed")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Service/api does not exist")),
        "{texts:?}"
    );

    select_finding_and_enter(&mut app, "Gateway/infra/edge is Programmed");
    assert_eq!(app.mode, Mode::Table);
    assert_eq!(app.kind_plural, "gateways");
    assert_eq!(app.namespace, "infra");
    assert_eq!(app.fields.as_deref(), Some("metadata.name=edge"));
}

#[tokio::test]
async fn explain_hpa_checks_conditions_pinned_max_and_drills_to_deployment() {
    let (app, rx) = test_app();
    let hpa = json!({
        "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": "web-hpa", "namespace": "default", "uid": "hpa-uid"},
        "spec": {
            "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"},
            "minReplicas": 2, "maxReplicas": 5
        },
        "status": {
            "currentReplicas": 5, "desiredReplicas": 5,
            "conditions": [
                {"type": "ScalingActive", "status": "True"},
                {"type": "ScalingLimited", "status": "True", "reason": "TooManyReplicas",
                 "message": "at max replicas"}
            ]
        }
    });
    let deploy = json!({
        "apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {"name": "web", "namespace": "default"},
        "spec": {"replicas": 5},
        "status": {"readyReplicas": 5}
    });

    let mut app = run_explain_with_status(
        app,
        rx,
        "horizontalpodautoscalers",
        hpa,
        "/apis/autoscaling/v2/namespaces/default/horizontalpodautoscalers/web-hpa",
        vec![(
            "/apis/apps/v1/namespaces/default/deployments/web",
            200,
            deploy,
        )],
    )
    .await;

    let texts = explain_texts(&app);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("pinned at maxReplicas (5)")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Deployment/web  5/5 ready")),
        "{texts:?}"
    );

    select_finding_and_enter(&mut app, "Deployment/web");
    assert_eq!(app.mode, Mode::Table);
    assert_eq!(app.kind_plural, "deployments");
    assert_eq!(app.fields.as_deref(), Some("metadata.name=web"));
}

#[tokio::test]
async fn explain_pdb_checks_disruptions_and_drills_to_unhealthy_pod() {
    let (mut app, rx) = test_app();
    app.cluster.register_kind(
        "policy",
        "PodDisruptionBudget",
        "poddisruptionbudgets",
        true,
    );
    let pdb = json!({
        "apiVersion": "policy/v1", "kind": "PodDisruptionBudget",
        "metadata": {"name": "db-pdb", "namespace": "default", "uid": "pdb-uid"},
        "spec": {
            "minAvailable": 2,
            "selector": {"matchLabels": {"app": "db"}}
        },
        "status": {
            "disruptionsAllowed": 0,
            "currentHealthy": 1,
            "desiredHealthy": 2,
            "expectedPods": 2
        }
    });
    let bad_pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": "db-1", "namespace": "default"},
        "status": {
            "phase": "Running",
            "conditions": [{"type": "Ready", "status": "False"}],
            "containerStatuses": [{"name": "db", "ready": false, "restartCount": 5,
                "state": {"waiting": {"reason": "CrashLoopBackOff"}}}]
        }
    });

    let mut app = run_explain_with_status(
        app,
        rx,
        "poddisruptionbudgets",
        pdb,
        "/apis/policy/v1/namespaces/default/poddisruptionbudgets/db-pdb",
        vec![(
            "/api/v1/namespaces/default/pods?labelSelector=app%3Ddb",
            200,
            json!({"apiVersion": "v1", "kind": "PodList", "metadata": {}, "items": [bad_pod]}),
        )],
    )
    .await;

    let texts = explain_texts(&app);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("0 disruptions allowed — blocking node drains")),
        "{texts:?}"
    );
    assert!(texts.iter().any(|t| t.starts_with("Pod/db-1")), "{texts:?}");

    select_finding_and_enter(&mut app, "Pod/db-1");
    assert_eq!(app.mode, Mode::Table);
    assert_eq!(app.kind_plural, "pods");
    assert_eq!(app.fields.as_deref(), Some("metadata.name=db-1"));
}

#[tokio::test]
async fn explain_certificate_traces_chain_and_drills_to_cluster_issuer_and_challenge() {
    let (mut app, rx) = test_app();
    app.cluster
        .register_kind("cert-manager.io", "Certificate", "certificates", true);
    app.cluster
        .register_kind("cert-manager.io", "ClusterIssuer", "clusterissuers", false);
    app.cluster.register_kind(
        "cert-manager.io",
        "CertificateRequest",
        "certificaterequests",
        true,
    );
    app.cluster
        .register_kind("acme.cert-manager.io", "Order", "orders", true);
    app.cluster
        .register_kind("acme.cert-manager.io", "Challenge", "challenges", true);

    let cert = json!({
        "apiVersion": "cert-manager.io/v1", "kind": "Certificate",
        "metadata": {"name": "web-cert", "namespace": "default", "uid": "cert-uid"},
        "spec": {
            "secretName": "web-tls",
            "issuerRef": {"name": "letsencrypt", "kind": "ClusterIssuer"}
        },
        "status": {
            "conditions": [{"type": "Ready", "status": "False", "reason": "Issuing", "message": "Issuing"}]
        }
    });
    let issuer = json!({
        "apiVersion": "cert-manager.io/v1", "kind": "ClusterIssuer",
        "metadata": {"name": "letsencrypt"},
        "status": {"conditions": [{"type": "Ready", "status": "True"}]}
    });
    let cr = json!({
        "apiVersion": "cert-manager.io/v1", "kind": "CertificateRequest",
        "metadata": {"name": "web-cert-1", "namespace": "default", "uid": "cr-uid",
            "ownerReferences": [{"apiVersion": "cert-manager.io/v1", "kind": "Certificate", "name": "web-cert", "uid": "cert-uid"}]},
        "status": {"conditions": [{"type": "Ready", "status": "False", "reason": "Pending", "message": "waiting"}]}
    });
    let order = json!({
        "apiVersion": "acme.cert-manager.io/v1", "kind": "Order",
        "metadata": {"name": "web-cert-ord", "namespace": "default", "uid": "ord-uid",
            "ownerReferences": [{"apiVersion": "cert-manager.io/v1", "kind": "CertificateRequest", "name": "web-cert-1", "uid": "cr-uid"}]},
        "status": {"state": "pending"}
    });
    let ch = json!({
        "apiVersion": "acme.cert-manager.io/v1", "kind": "Challenge",
        "metadata": {"name": "web-cert-ch", "namespace": "default", "uid": "ch-uid",
            "ownerReferences": [{"apiVersion": "acme.cert-manager.io/v1", "kind": "Order", "name": "web-cert-ord", "uid": "ord-uid"}]},
        "spec": {"type": "DNS-01", "dnsName": "app.example.com"},
        "status": {"state": "invalid", "reason": "TXT record not propagated"}
    });

    let mut app = run_explain_with_status(
        app,
        rx,
        "certificates",
        cert,
        "/apis/cert-manager.io/v1/namespaces/default/certificates/web-cert",
        vec![
            (
                "/api/v1/namespaces/default/secrets/web-tls",
                404,
                status_error(404, "NotFound", "missing"),
            ),
            (
                "/apis/cert-manager.io/v1/clusterissuers/letsencrypt",
                200,
                issuer,
            ),
            (
                "/apis/cert-manager.io/v1/namespaces/default/certificaterequests",
                200,
                json!({"apiVersion": "cert-manager.io/v1", "kind": "CertificateRequestList", "metadata": {}, "items": [cr]}),
            ),
            (
                "/apis/acme.cert-manager.io/v1/namespaces/default/orders",
                200,
                json!({"apiVersion": "acme.cert-manager.io/v1", "kind": "OrderList", "metadata": {}, "items": [order]}),
            ),
            (
                "/apis/acme.cert-manager.io/v1/namespaces/default/challenges",
                200,
                json!({"apiVersion": "acme.cert-manager.io/v1", "kind": "ChallengeList", "metadata": {}, "items": [ch]}),
            ),
        ],
    )
    .await;

    let texts = explain_texts(&app);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("target Secret/web-tls does not exist")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("TXT record not propagated")),
        "{texts:?}"
    );

    // Cluster-scoped drill clears namespace.
    select_finding_and_enter(&mut app, "ClusterIssuer/letsencrypt");
    assert_eq!(app.mode, Mode::Table);
    assert_eq!(app.kind_plural, "clusterissuers");
    assert_eq!(app.namespace, "");
    assert_eq!(app.fields.as_deref(), Some("metadata.name=letsencrypt"));
}

#[tokio::test]
async fn explain_external_secret_checks_store_secret_and_drills_to_store() {
    let (mut app, rx) = test_app();
    app.cluster.register_kind_version(
        "external-secrets.io",
        "v1beta1",
        "ExternalSecret",
        "externalsecrets",
        true,
    );
    app.cluster.register_kind_version(
        "external-secrets.io",
        "v1beta1",
        "ClusterSecretStore",
        "clustersecretstores",
        false,
    );

    let es = json!({
        "apiVersion": "external-secrets.io/v1beta1", "kind": "ExternalSecret",
        "metadata": {"name": "api-keys", "namespace": "default", "uid": "es-uid"},
        "spec": {
            "refreshInterval": "30m",
            "secretStoreRef": {"name": "aws-sm", "kind": "ClusterSecretStore"},
            "target": {"name": "api-secret"}
        },
        "status": {
            "conditions": [{
                "type": "Ready", "status": "False", "reason": "SecretSyncedError",
                "message": "access denied reading secret"
            }]
        }
    });
    let store = json!({
        "apiVersion": "external-secrets.io/v1beta1", "kind": "ClusterSecretStore",
        "metadata": {"name": "aws-sm"},
        "status": {"conditions": [{
            "type": "Ready", "status": "False", "reason": "InvalidProviderConfig",
            "message": "STS assume role failed"
        }]}
    });

    let mut app = run_explain_with_status(
        app,
        rx,
        "externalsecrets",
        es,
        "/apis/external-secrets.io/v1beta1/namespaces/default/externalsecrets/api-keys",
        vec![
            (
                "/api/v1/namespaces/default/secrets/api-secret",
                404,
                status_error(404, "NotFound", "secret not created"),
            ),
            (
                "/apis/external-secrets.io/v1beta1/clustersecretstores/aws-sm",
                200,
                store,
            ),
        ],
    )
    .await;

    let texts = explain_texts(&app);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("SecretSyncedError: access denied")),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("STS assume role failed")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("target Secret/api-secret does not exist")),
        "{texts:?}"
    );

    select_finding_and_enter(&mut app, "ClusterSecretStore/aws-sm");
    assert_eq!(app.mode, Mode::Table);
    assert_eq!(app.kind_plural, "clustersecretstores");
    assert_eq!(app.namespace, "");
    assert_eq!(app.fields.as_deref(), Some("metadata.name=aws-sm"));
}

#[tokio::test]
async fn explain_drops_stale_context_epoch_and_cancels_on_close() {
    let (mut app, _rx) = test_app();
    app.switch_kind("services");
    apply(
        &mut app,
        json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "api", "namespace": "default", "uid": "svc-uid"},
            "spec": {"type": "ExternalName", "externalName": "api.example.com"}
        }),
    );
    app.table_state.select(Some(0));
    app.handle_key(press(KeyCode::Char('X'))).unwrap();
    assert_eq!(app.mode, Mode::Explain);

    let stale_epoch = app.context_epoch;
    let request = app.explain_request;
    let claim = current_claim(&app);

    // Simulate a context switch advancing context_epoch even if generation/request matched.
    app.context_epoch += 1;
    app.handle_msg(Msg::Explain {
        epoch: stale_epoch,
        generation: app.generation,
        request,
        claim,
        title: "stale".into(),
        source: None,
        findings: vec![crate::explain::Finding {
            indent: 0,
            level: crate::explain::Level::Critical,
            text: "stale context finding".into(),
            target: None,
        }],
        pods: Vec::new(),
    });
    assert!(
        app.explain_items.is_empty(),
        "stale context_epoch must be dropped"
    );

    // Closing Explain via Esc cancels any pending request.
    let before_close = app.explain_request;
    app.handle_key(press(KeyCode::Esc)).unwrap();
    assert_eq!(app.mode, Mode::Table);
    assert_ne!(app.explain_request, before_close);
    assert!(app.explain_task.is_none());
}
