use k8s_openapi::api::core::v1::Service;
use kube::core::DynamicObject;
use serde_json::json;
use tokio::sync::mpsc::{self, Receiver, Sender};

use crate::app::App;
use crate::k8s::Cluster;
use crate::store::{Msg, row_key};

pub fn wrapped_height(raw: &str, width: usize) -> usize {
    crate::ui::wrapped_height(raw, width)
}

pub fn pod(i: usize) -> DynamicObject {
    let ns = format!("ns-{}", i % 24);
    let phase = match i % 7 {
        0 => "Pending",
        1 => "Succeeded",
        _ => "Running",
    };
    let ready = !i.is_multiple_of(5);
    let restarts = (i % 11) as i64;
    let waiting = if i.is_multiple_of(13) {
        json!({ "waiting": { "reason": "CrashLoopBackOff" } })
    } else {
        json!({ "running": { "startedAt": "2026-08-30T09:00:00Z" } })
    };

    serde_json::from_value(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": format!("workload-{i:05}-7d9f8b6c5d-{:04x}", i * 7919 % 65536),
            "namespace": ns,
            "uid": format!("00000000-0000-0000-0000-{i:012}"),
            "resourceVersion": format!("{}", 100_000 + i),
            "creationTimestamp": "2026-08-30T08:00:00Z",
            "labels": {
                "app.kubernetes.io/name": format!("svc-{}", i % 40),
                "app.kubernetes.io/instance": format!("svc-{}-prod", i % 40),
                "pod-template-hash": format!("{:x}", i * 104_729 % 1_048_576),
            },
            "annotations": {
                "prometheus.io/scrape": "true",
                "prometheus.io/port": "9090",
            },
        },
        "spec": {
            "nodeName": format!("node-{:03}", i % 79),
            "containers": [
                { "name": "app", "image": format!("registry.example.com/svc-{}:v1.4.2", i % 40) },
                { "name": "sidecar", "image": "registry.example.com/envoy:v1.31.0" },
            ],
        },
        "status": {
            "phase": phase,
            "podIP": format!("10.{}.{}.{}", i / 65536 % 256, i / 256 % 256, i % 256),
            "containerStatuses": [
                {
                    "name": "app",
                    "ready": ready,
                    "restartCount": restarts,
                    "state": waiting,
                },
                {
                    "name": "sidecar",
                    "ready": true,
                    "restartCount": 0,
                    "state": { "running": { "startedAt": "2026-08-30T09:00:00Z" } },
                },
            ],
        },
    }))
    .expect("bench pod fixture is valid")
}

pub fn application(i: usize) -> DynamicObject {
    let sync = match i % 5 {
        0 => "OutOfSync",
        1 => "Unknown",
        _ => "Synced",
    };
    let health = match i % 7 {
        0 => "Degraded",
        1 => "Progressing",
        2 => "Missing",
        _ => "Healthy",
    };
    let policy = match i % 3 {
        0 => json!({}),
        1 => json!({ "automated": {} }),
        _ => json!({ "automated": { "prune": true, "selfHeal": true } }),
    };
    let resources: Vec<_> = (0..(i % 9))
        .map(|r| {
            json!({
                "group": "apps", "version": "v1", "kind": "Deployment",
                "namespace": format!("ns-{}", i % 24),
                "name": format!("app-{i}-{r}"),
                "status": "Synced", "health": { "status": "Healthy" }
            })
        })
        .collect();

    serde_json::from_value(json!({
        "apiVersion": "argoproj.io/v1alpha1",
        "kind": "Application",
        "metadata": {
            "name": format!("application-{i:05}"),
            "namespace": "argocd",
            "creationTimestamp": "2026-06-01T00:00:00Z"
        },
        "spec": {
            "project": format!("project-{}", i % 12),
            "source": {
                "repoURL": "https://gitlab.example.com/group/subgroup/repository",
                "path": "deploy/overlays/production",
                "targetRevision": "HEAD"
            },
            "destination": {
                "server": "https://kubernetes.default.svc",
                "namespace": format!("ns-{}", i % 24)
            },
            "syncPolicy": policy
        },
        "status": {
            "sync": { "status": sync, "revision": "53e28ff20cc530b9ada2173fbbd64d48338583ba" },
            "health": { "status": health },
            "resources": resources
        }
    }))
    .expect("valid Application")
}

// A Helm release storage Secret, encoded exactly like the real thing
// (base64 -> base64 -> gzip -> JSON), so `helm::decode` does its real work.
pub fn helm_secret(i: usize) -> DynamicObject {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    let name = format!("release-{}", i % 60);
    let ns = format!("ns-{}", i % 24);
    let revision = (i % 5 + 1) as i64;
    let manifest = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: x\n".repeat(200);
    let release_json = json!({
        "name": name,
        "namespace": ns,
        "version": revision,
        "info": {
            "status": "deployed",
            "description": format!("Upgrade complete (revision {revision})"),
            "last_deployed": "2026-08-30T10:30:00Z",
            "notes": "thanks for installing",
        },
        "chart": {
            "metadata": { "name": "mychart", "version": "1.0.0", "appVersion": "2.0.0" },
        },
        "config": { "replicaCount": revision },
        "manifest": manifest,
    })
    .to_string();

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(release_json.as_bytes()).expect("gzip fixture");
    let gzipped = gz.finish().expect("gzip fixture");
    let wire = BASE64.encode(BASE64.encode(gzipped));

    serde_json::from_value(json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": format!("sh.helm.release.v1.{name}.v{revision}"),
            "namespace": ns,
            "resourceVersion": format!("{}", 200_000 + i),
            "creationTimestamp": "2026-08-30T08:00:00Z",
            "labels": { "owner": "helm", "name": name, "version": revision.to_string() },
        },
        "type": "helm.sh/release.v1",
        "data": { "release": wire },
    }))
    .expect("bench helm fixture is valid")
}

pub fn helm_release_json(i: usize) -> Vec<u8> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use std::io::Read as _;

    let secret = helm_secret(i);
    let wire = secret
        .data
        .pointer("/data/release")
        .and_then(serde_json::Value::as_str)
        .expect("fixture carries a release payload");
    let helm_encoded = BASE64.decode(wire).expect("outer base64");
    let gzipped = BASE64.decode(helm_encoded).expect("inner base64");
    let mut gz = flate2::read::GzDecoder::new(&gzipped[..]);
    let mut json = Vec::new();
    gz.read_to_end(&mut json).expect("gunzip");
    json
}

// Criterion runs benchmarks on a bare thread, but building a kube `Client`
// spawns a tower buffer worker and panics without a reactor. One process-wide
// runtime, kept alive for the whole run, is enough: the offline client never
// actually issues a request.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("bench runtime")
    })
}

pub fn app() -> (App, Receiver<Msg>) {
    let _guard = runtime().enter();
    let (tx, rx) = mpsc::channel(4096);
    (App::new(Cluster::fake(), tx), rx)
}

pub fn seed(app: &mut App, objs: impl IntoIterator<Item = DynamicObject>) {
    for o in objs {
        let key = row_key(&o);
        app.handle_msg(Msg::Applied {
            generation: app.generation,
            key,
            obj: Box::new(o),
        });
    }
}

pub fn pods_app(n: usize) -> (App, Receiver<Msg>) {
    let (mut a, rx) = app();
    a.kind_plural = "pods".to_string();
    a.kind = a.cluster.resolve("pods");
    a.bench_refresh_view_spec();
    seed(&mut a, (0..n).map(pod));
    (a, rx)
}

pub fn faults_pods_app(n: usize) -> (App, Receiver<Msg>) {
    let (mut app, rx) = pods_app(n);
    app.faults_only = true;
    app.bench_invalidate_rows();
    app.table_state.select(Some(0));
    (app, rx)
}

pub fn items(n: usize) -> crate::store::Items {
    (0..n)
        .map(pod)
        .map(|o| (row_key(&o).into(), std::sync::Arc::new(o)))
        .collect()
}

pub fn deep_clone_items(items: &crate::store::Items) -> Vec<DynamicObject> {
    items.values().map(|o| (**o).clone()).collect()
}

pub fn arc_clone_items(items: &crate::store::Items) -> crate::store::Items {
    items.clone()
}

pub fn helm_app(n: usize) -> (App, Receiver<Msg>) {
    let (mut a, rx) = app();
    a.kind_plural = "helm".to_string();
    seed(&mut a, (0..n).map(helm_secret));
    (a, rx)
}

pub fn fleet_marks_for_all(app: &App) -> usize {
    app.filtered_contexts()
        .iter()
        .filter(|c| app.is_fleet_context(c))
        .count()
}

pub fn contexts_app(n: usize) -> (App, Receiver<Msg>) {
    let (mut a, rx) = app();
    a.ctx_list = (0..n).map(|i| format!("cluster-{i:03}")).collect();
    a.fleet_cfg.contexts = (0..n)
        .step_by(2)
        .map(|i| format!("cluster-{i:03}"))
        .collect();
    (a, rx)
}

pub fn invalidate(app: &App) {
    app.bench_invalidate_rows();
}

pub fn touch_one(app: &mut App, i: usize) {
    let o = pod(i);
    let key = row_key(&o);
    app.handle_msg(Msg::Applied {
        generation: app.generation,
        key,
        obj: Box::new(o),
    });
}

pub fn log_lines(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| match i % 8 {
            0 => format!(
                r#"{{"level":"info","ts":"2026-08-30T10:00:{:02}Z","msg":"reconcile complete","controller":"deployment","attempt":{i}}}"#,
                i % 60
            ),
            1 => format!("E0830 10:00:{:02}.123456       1 controller.go:214] failed to sync {i}", i % 60),
            2 => format!("\x1b[32mINFO\x1b[0m  request served path=/healthz status=200 duration={i}ms"),
            3 => format!("W0830 10:00:{:02}.000000       1 warnings.go:70] deprecated field in use ({i})", i % 60),
            _ => format!(
                "2026-08-30T10:00:{:02}Z  serving request id={i} peer=10.0.{}.{} bytes={}",
                i % 60,
                i / 256 % 256,
                i % 256,
                i * 13 % 8192
            ),
        })
        .collect()
}

pub fn log_lines_wide(n: usize) -> Vec<String> {
    let mut v = log_lines(n);
    for (i, l) in v.iter_mut().enumerate() {
        if i % 10 == 0 {
            l.push_str(" — 日本語のログ行、幅の計算が必要");
        }
    }
    v
}

pub fn channel() -> (Sender<Msg>, Receiver<Msg>) {
    mpsc::channel(4096)
}

pub fn services(n: usize) -> Vec<Service> {
    (0..n)
        .map(|i| {
            serde_json::from_value(json!({
                "metadata": {
                    "name": format!("backend-{i:04}"),
                    "namespace": format!("ns-{:04}", n - i),
                },
                "spec": {
                    "ports": [
                        {"name": "metrics", "port": 8080},
                        {"port": if i.is_multiple_of(2) { 9428 } else { 9090 }},
                    ]
                }
            }))
            .expect("bench Service fixture is valid")
        })
        .collect()
}

pub fn pick_log_service(services: &[Service]) -> Option<(String, String, i32)> {
    crate::providers::bench_pick_log_service(services)
}

pub fn pick_metrics_service(services: &[Service]) -> Option<(String, String, i32)> {
    crate::providers::bench_pick_metrics_service(services)
}

pub fn pick_log_service_collected(services: &[Service]) -> Option<(String, String, i32)> {
    let candidates: Vec<(&Service, i32)> = services
        .iter()
        .filter_map(|service| {
            let ports = service.spec.as_ref()?.ports.as_ref()?;
            let port = ports
                .iter()
                .find(|port| port.name.as_deref() == Some("http"))
                .or_else(|| ports.iter().find(|port| port.port == 9428))
                .or_else(|| ports.first())?;
            Some((service, port.port))
        })
        .collect();
    finish_collected(candidates)
}

pub fn pick_metrics_service_collected(services: &[Service]) -> Option<(String, String, i32)> {
    let candidates: Vec<(&Service, i32)> = services
        .iter()
        .filter_map(|service| {
            let ports = service.spec.as_ref()?.ports.as_ref()?;
            let port = ports
                .iter()
                .find(|port| port.name.as_deref() == Some("http"))
                .or_else(|| {
                    ports
                        .iter()
                        .find(|port| matches!(port.port, 9090 | 8428 | 8429))
                })
                .or_else(|| ports.first())?;
            Some((service, port.port))
        })
        .collect();
    finish_collected(candidates)
}

fn finish_collected(candidates: Vec<(&Service, i32)>) -> Option<(String, String, i32)> {
    let (service, port) = candidates.iter().min_by_key(|(service, _)| {
        (
            service.metadata.namespace.as_deref().unwrap_or_default(),
            service.metadata.name.as_deref().unwrap_or_default(),
        )
    })?;
    Some((
        service.metadata.namespace.clone().unwrap_or_default(),
        service.metadata.name.clone().unwrap_or_default(),
        *port,
    ))
}
