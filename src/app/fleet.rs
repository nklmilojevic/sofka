use super::*;

use crate::fleet::{FleetRow, FleetStatus};

const FLEET_CONCURRENCY: usize = 4;
const FLEET_TIMEOUT_SECS: u64 = 8;

const DEGRADED_APPLICATIONS_FILTER: &str =
    "sync=OutOfSync||health=Degraded||health=Missing||health=Unknown";

impl App {
    pub fn fleet_contexts(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .fleet_cfg
            .contexts
            .iter()
            .filter(|c| !self.fleet_marks.removed.contains(c))
            .cloned()
            .collect();
        for c in &self.fleet_marks.added {
            if !out.contains(c) {
                out.push(c.clone());
            }
        }
        out
    }

    pub fn is_fleet_context(&self, ctx: &str) -> bool {
        let listed = self.fleet_cfg.contexts.iter().any(|c| c == ctx)
            && !self.fleet_marks.removed.iter().any(|c| c == ctx);
        listed || self.fleet_marks.added.iter().any(|c| c == ctx)
    }

    pub(super) fn toggle_fleet_context(&mut self, ctx: &str) {
        if self.is_fleet_context(ctx) {
            self.fleet_marks.added.retain(|c| c != ctx);
            if self.fleet_cfg.contexts.iter().any(|c| c == ctx)
                && !self.fleet_marks.removed.iter().any(|c| c == ctx)
            {
                self.fleet_marks.removed.push(ctx.to_string());
            }
            self.flash = format!("fleet − {ctx}");
        } else {
            self.fleet_marks.removed.retain(|c| c != ctx);
            self.fleet_marks.added.push(ctx.to_string());
            self.flash = format!("fleet + {ctx}");
        }
        self.flash_err = false;
        if let Some(path) = self.fleet_marks_path.clone() {
            let result = match &self.state_writer {
                Some(writer) => writer.save_fleet(self.fleet_marks.clone(), path),
                None => self.fleet_marks.save(&path),
            };
            if let Err(e) = result {
                self.flash_warn(&format!("fleet mark not saved: {e}"));
            }
        }
    }

    pub(super) fn open_fleet(&mut self) {
        let contexts = self.fleet_contexts();
        if contexts.is_empty() {
            self.flash_warn(
                "no fleet contexts — set [fleet] contexts = [\"ctx-a\", …] or mark them with space in :ctx",
            );
            return;
        }
        self.bump_generation();
        self.stash_view_snapshot();
        self.store.clear();
        self.invalidate_rows();

        self.fleet_rows = contexts
            .iter()
            .map(|ctx| {
                let cluster = crate::k8s::cluster_name_for_context(ctx);
                let readonly = self
                    .readonly_override
                    .unwrap_or_else(|| self.config.resolve(ctx, &cluster).config.readonly);
                FleetRow::connecting(ctx.clone(), readonly)
            })
            .collect();
        self.fleet_state.select(Some(0));
        self.flash = format!("fleet — {} contexts", self.fleet_rows.len());
        self.flash_err = false;
        self.mode = Mode::Fleet;
        self.spawn_fleet_gathers();
    }

    fn spawn_fleet_gathers(&mut self) {
        let allow_v1_client_cert = self.cluster.allow_v1_client_cert;
        let no_tls_resumption = self.cluster.no_tls_resumption;
        let sema = Arc::new(tokio::sync::Semaphore::new(FLEET_CONCURRENCY));
        for row in &self.fleet_rows {
            let ctx = row.context.clone();
            let readonly = row.readonly;
            let tx = self.tx.clone();
            let genr = self.generation;
            let sema = sema.clone();
            let handle = tokio::spawn(async move {
                let _permit = sema.acquire().await;
                let dur = Duration::from_secs(FLEET_TIMEOUT_SECS);
                let row = match tokio::time::timeout(
                    dur,
                    gather_context(&ctx, readonly, allow_v1_client_cert, no_tls_resumption),
                )
                .await
                {
                    Ok(row) => row,
                    Err(_) => {
                        let mut r = FleetRow::connecting(ctx.clone(), readonly);
                        r.status = FleetStatus::Error("timed out".into());
                        r
                    }
                };
                let _ = tx
                    .send(Msg::FleetRow {
                        generation: genr,
                        row: Box::new(row),
                    })
                    .await;
            });
            self.tasks.push(handle);
        }
    }

    pub(super) fn apply_fleet_row(&mut self, row: FleetRow) {
        if let Some(slot) = self
            .fleet_rows
            .iter_mut()
            .find(|r| r.context == row.context)
        {
            *slot = row;
        }
    }

    pub(super) fn key_fleet(&mut self, key: KeyInput) {
        let len = self.fleet_rows.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => self.mode = Mode::Table,
            (Some(Action::Down), _) => list_step(&mut self.fleet_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.fleet_state, len, false),
            (Some(Action::Refresh), _) => {
                for r in &mut self.fleet_rows {
                    *r = FleetRow::connecting(r.context.clone(), r.readonly);
                }
                self.spawn_fleet_gathers();
            }
            (Some(Action::Accept), _) => {
                if let Some(row) = self
                    .fleet_state
                    .selected()
                    .and_then(|i| self.fleet_rows.get(i))
                {
                    let ctx = row.context.clone();
                    self.mode = Mode::Table;
                    if row.argocd_degraded.unwrap_or(0) > 0 {
                        self.apply_resource_query(crate::filter::ResourceQuery {
                            resource: "applications".into(),
                            namespace: Some("*".into()),
                            context: Some(ctx),
                            layout: None,
                            filter: DEGRADED_APPLICATIONS_FILTER.into(),
                        });
                    } else {
                        self.switch_context(ctx);
                    }
                }
            }
            _ => {}
        }
    }
}

async fn gather_context(
    ctx: &str,
    readonly: bool,
    allow_v1_client_cert: bool,
    no_tls_resumption: bool,
) -> FleetRow {
    let mut row = FleetRow::connecting(ctx.to_string(), readonly);
    let cluster = match Cluster::connect_context(ctx, allow_v1_client_cert, no_tls_resumption).await
    {
        Ok(c) => c,
        Err(e) => {
            row.status = FleetStatus::Error(short_error(&format!("{e:#}")));
            return row;
        }
    };
    row.version = if cluster.server_version.is_empty() {
        "?".into()
    } else {
        cluster.server_version.clone()
    };
    let client = cluster.client.clone();

    let mut warn = None;

    if let Some(k) = cluster.resolve("nodes") {
        let nodes = list_or_warn(&client, &k.ar, false, "", &mut warn).await;
        row.nodes_total = nodes.len();
        row.nodes_ready = nodes.iter().filter(|o| node_ready(o)).count();
    }

    if let Some(k) = cluster.resolve("pods") {
        let pods = list_or_warn(&client, &k.ar, k.namespaced, "", &mut warn).await;
        update_pod_counts(&mut row, &pods);
    }

    row.flux_failed = count_flux_failures(&cluster, &client, &mut warn).await;

    if let Some(k) = cluster.resolve_in_group("Application", ARGOCD_GROUP) {
        row.argocd_degraded = count_degraded_applications(&client, &k.ar, &mut warn).await;
    }

    row.status = match warn {
        Some(w) => FleetStatus::Error(short_error(&w)),
        None => FleetStatus::Ok,
    };
    row
}

async fn count_flux_failures(
    cluster: &Cluster,
    client: &Client,
    warn: &mut Option<String>,
) -> Option<usize> {
    let kinds = [
        cluster.resolve("kustomizations"),
        cluster.resolve("helmreleases"),
        cluster
            .resolve_in_group("Terraform", TOFU_CONTROLLER_GROUP)
            .filter(|k| crate::gitops::is_terraform(&k.ar.group, &k.ar.plural)),
    ];
    let mut flux_failed = None;
    for k in kinds.into_iter().flatten() {
        let items = list_or_warn(client, &k.ar, k.namespaced, "", warn).await;
        let failed = items.iter().filter(|o| ready_is_false(o)).count();
        *flux_failed.get_or_insert(0) += failed;
    }
    flux_failed
}

const APPLICATION_PAGE: u32 = 500;

const APPLICATION_PAGE_LIMIT: usize = 500;

pub(super) async fn count_degraded_applications(
    client: &Client,
    ar: &ApiResource,
    warn: &mut Option<String>,
) -> Option<usize> {
    let api: Api<DynamicObject> = Api::all_with(client.clone(), ar);
    let mut degraded = 0;
    let mut token: Option<String> = None;
    for _ in 0..APPLICATION_PAGE_LIMIT {
        let mut params = ListParams::default().limit(APPLICATION_PAGE);
        if let Some(t) = &token {
            params = params.continue_token(t);
        }
        let page = match api.list(&params).await {
            Ok(page) => page,
            Err(e) => {
                warn.get_or_insert(format!("listing {}: {e}", ar.plural));
                return None;
            }
        };
        degraded += page
            .items
            .iter()
            .filter(|o| application_degraded(o))
            .count();
        token = page.metadata.continue_.filter(|t| !t.is_empty());
        if token.is_none() {
            return Some(degraded);
        }
    }
    warn.get_or_insert(format!("listing {}: too many pages", ar.plural));
    None
}

pub(super) fn application_degraded(obj: &DynamicObject) -> bool {
    crate::argocd::sync_status(obj) == "OutOfSync"
        || matches!(
            crate::argocd::health_status(obj),
            "Degraded" | "Missing" | "Unknown"
        )
}

pub(super) fn update_pod_counts(row: &mut FleetRow, pods: &[DynamicObject]) {
    row.pods_total = pods.len();
    row.pods_unhealthy = pods.iter().filter(|o| !pod_healthy(o)).count();
}

fn pod_healthy(o: &DynamicObject) -> bool {
    if o.metadata.deletion_timestamp.is_some() {
        return false;
    }
    match phase(o).as_str() {
        "Succeeded" => true,
        "Running" => o
            .data
            .pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|cs| {
                cs.iter().any(|c| {
                    c.get("type").and_then(Value::as_str) == Some("Ready")
                        && c.get("status").and_then(Value::as_str) == Some("True")
                })
            }),
        _ => false,
    }
}

fn ready_is_false(o: &DynamicObject) -> bool {
    o.data
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .is_some_and(|cs| {
            cs.iter().any(|c| {
                c.get("type").and_then(Value::as_str) == Some("Ready")
                    && c.get("status").and_then(Value::as_str) == Some("False")
            })
        })
}

fn short_error(e: &str) -> String {
    crate::text::ellipsize(e.lines().next().unwrap_or(e).trim(), 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pod(phase: &str, deleting: bool) -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "web",
                "deletionTimestamp": deleting.then_some("2026-09-07T10:00:00Z"),
            },
            "status": {
                "phase": phase,
                "conditions": [{"type": "Ready", "status": "True"}],
            },
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn flux_failures_count_terraforms_only_when_the_crd_exists() {
        for plural in [None, Some("terraforms"), Some("terraformstacks")] {
            let terraform_crd = plural == Some("terraforms");
            let mut cluster = Cluster::fake();
            if let Some(plural) = plural {
                cluster.register_kind_version(
                    TOFU_CONTROLLER_GROUP,
                    "v1alpha2",
                    "Terraform",
                    plural,
                    true,
                );
            }
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = requests.clone();
            let client = Client::new(
                tower::service_fn(move |request: http::Request<kube::client::Body>| {
                    let path = request.uri().path().to_string();
                    seen.lock().unwrap().push(path.clone());
                    let ready = |status: &str, reason: &str| {
                        json!({
                            "metadata": {"name": format!("{status}-{reason}"), "namespace": "default"},
                            "status": {"conditions": [
                                {"type": "Ready", "status": status, "reason": reason}
                            ]}
                        })
                    };
                    let items = match path.rsplit('/').next().unwrap() {
                        "kustomizations" => vec![ready("False", "BuildFailed"), ready("True", "")],
                        "helmreleases" => vec![ready("Unknown", "Progressing")],
                        "terraforms" => vec![
                            ready("False", "TerraformAppliedFail"),
                            ready("False", "ArtifactFailed"),
                            ready("Unknown", "TerraformPlannedWithChanges"),
                        ],
                        other => panic!("unexpected list of {other}"),
                    };
                    let list =
                        json!({"apiVersion": "v1", "kind": "List", "metadata": {}, "items": items});
                    async move {
                        Ok::<_, std::convert::Infallible>(http::Response::new(
                            http_body_util::Full::new(hyper::body::Bytes::from(list.to_string())),
                        ))
                    }
                }),
                "default",
            );
            let mut warn = None;
            let failed = count_flux_failures(&cluster, &client, &mut warn).await;
            assert_eq!(warn, None, "{plural:?}");
            assert_eq!(
                failed,
                Some(if terraform_crd { 3 } else { 1 }),
                "{plural:?}"
            );
            assert_eq!(
                requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|p| p.starts_with("/apis/infra.contrib.fluxcd.io/")),
                terraform_crd,
                "{plural:?}"
            );
        }
    }

    #[test]
    fn terminating_pods_are_unhealthy() {
        for phase in ["Running", "Succeeded"] {
            assert!(pod_healthy(&pod(phase, false)), "{phase}");
            assert!(!pod_healthy(&pod(phase, true)), "{phase}");
        }
    }

    #[tokio::test]
    async fn degraded_applications_filter_matches_application_degraded() {
        let mut cluster = Cluster::fake();
        cluster.register_kind_version(
            ARGOCD_GROUP,
            "v1alpha1",
            "Application",
            "applications",
            true,
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(1024);
        let mut app = App::new(cluster, tx);
        app.namespace = String::new();
        app.switch_kind("applications");

        let syncs = ["Synced", "OutOfSync", "Unknown", ""];
        let healths = [
            "Healthy",
            "Progressing",
            "Suspended",
            "Degraded",
            "Missing",
            "Unknown",
            "",
        ];
        let mut expected_degraded = Vec::new();
        for (si, sync) in syncs.iter().enumerate() {
            for (hi, health) in healths.iter().enumerate() {
                let name = format!("app-{si}-{hi}");
                let obj: DynamicObject = serde_json::from_value(json!({
                    "apiVersion": "argoproj.io/v1alpha1",
                    "kind": "Application",
                    "metadata": {"name": name, "namespace": "argocd"},
                    "status": {
                        "sync": {"status": sync},
                        "health": {"status": health},
                    }
                }))
                .unwrap();
                if application_degraded(&obj) {
                    expected_degraded.push(name);
                }
                let key = crate::store::row_key(&obj);
                app.handle_msg(Msg::Applied {
                    generation: app.generation,
                    key,
                    obj: Box::new(obj),
                });
            }
        }
        expected_degraded.sort();
        assert_eq!(
            app.rows().len(),
            syncs.len() * healths.len(),
            "flash={} kind={:?} store={}",
            app.flash,
            app.kind_plural,
            app.store.len()
        );

        let parsed = crate::filter::parse(DEGRADED_APPLICATIONS_FILTER);
        assert_eq!(parsed.error(), None, "{parsed:?}");
        app.filter = DEGRADED_APPLICATIONS_FILTER.into();
        app.clear_rows_cache();
        let mut actual_degraded: Vec<String> = app
            .rows()
            .iter()
            .filter_map(|o| o.metadata.name.clone())
            .collect();
        actual_degraded.sort();
        assert_eq!(actual_degraded, expected_degraded);
    }
}
