use super::*;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use tokio::time::timeout;

pub(crate) const VIEW: &str = "api-resources";

pub(super) const NAMES: &[&str] = &[VIEW, "aliases"];

pub const SELECTOR_WARNING: &str =
    "api-resources lists discovered kinds and supports local filters only";

pub fn is_alias(input: &str) -> bool {
    NAMES.contains(&input.trim().to_lowercase().as_str())
}

const DISCOVERY_TIME: Duration = Duration::from_secs(30);

const ALLOWED: &[Action] = &[
    Action::Up,
    Action::Down,
    Action::First,
    Action::Last,
    Action::PageUp,
    Action::PageDown,
    Action::HalfPageUp,
    Action::HalfPageDown,
    Action::Left,
    Action::Right,
    Action::Filter,
    Action::Back,
    Action::Exit,
    Action::Open,
    Action::Sort,
    Action::InvertSort,
    Action::Wide,
    Action::Namespaces,
    Action::Contexts,
    Action::AllNamespaces,
    Action::ApiResources,
    Action::HistoryBack,
    Action::HistoryForward,
    Action::NextView,
    Action::PreviousView,
    Action::Refresh,
    Action::RestartOrRefresh,
    Action::CopyName,
    Action::CopyCell,
    Action::Command,
    Action::Help,
];

fn identity() -> Kind {
    Kind {
        ar: ApiResource {
            group: String::new(),
            version: "v1".into(),
            api_version: "v1".into(),
            kind: "ApiResource".into(),
            plural: VIEW.into(),
        },
        namespaced: false,
        scalable: false,
    }
}

pub(crate) fn key(obj: &DynamicObject) -> String {
    format!(
        "{}/{}/{}",
        obj.data["apiVersion"].as_str().unwrap_or(""),
        obj.data["plural"].as_str().unwrap_or(""),
        obj.data["kind"].as_str().unwrap_or(""),
    )
}

pub fn row(resource: &crate::k8s::DiscoveredResource, aliases: &[String]) -> DynamicObject {
    let kind = &resource.kind;
    let scope = if kind.namespaced {
        "Namespaced"
    } else {
        "Cluster"
    };
    DynamicObject {
        types: None,
        metadata: ObjectMeta {
            name: Some(kind.title()),
            ..Default::default()
        },
        data: json!({
            "plural": kind.ar.plural,
            "aliases": aliases.join(","),
            "apiVersion": kind.ar.api_version,
            "group": kind.ar.group,
            "version": kind.ar.version,
            "scope": scope,
            "namespaced": kind.namespaced,
            "kind": kind.ar.kind,
            "scalable": kind.scalable,
        }),
    }
}

fn summary_message(count: usize, warning: Option<String>) -> (String, bool) {
    let mut message = format!("{count} API resource{}", if count == 1 { "" } else { "s" });
    let has_warning = warning.is_some();
    if let Some(warning) = warning {
        message.push_str(&format!(" · {warning}"));
    }
    (message, has_warning)
}

impl App {
    pub fn api_resources_active(&self) -> bool {
        self.kind_plural == VIEW
            && self
                .kind
                .as_ref()
                .is_some_and(|k| k.ar.group.is_empty() && k.ar.kind == identity().ar.kind)
    }

    pub(super) fn open_api_resources(&mut self) {
        self.open_api_resources_with_filter(String::new());
    }

    pub(super) fn open_api_resources_with_filter(&mut self, filter: String) {
        let parsed = crate::filter::parse(&filter);
        if parsed.labels().is_some() || parsed.fields().is_some() {
            self.flash_warn(SELECTOR_WARNING);
            return;
        }
        if self.api_resources_active() {
            return;
        }
        self.save_history_filter();
        self.set_root_view(identity());
        self.filter = filter;
        self.record_history();
        self.start_watch();
    }

    pub(super) fn set_api_resources_root(&mut self) {
        self.set_root_view(identity());
    }

    pub(super) fn populate_api_resources_store(&mut self) -> usize {
        if self.store.begin_reset() {
            self.clear_rows_cache();
        }
        let rows: Vec<DynamicObject> = self
            .cluster
            .discovered_resources()
            .iter()
            .filter(|r| r.listable)
            .map(|r| {
                let aliases = self.cluster.aliases_for(&r.kind);
                row(r, &aliases)
            })
            .collect();
        let count = rows.len();
        for obj in rows {
            let key = key(&obj);
            self.apply_watched(None, key, obj);
        }
        if self.store.finish_sync() {
            self.clear_rows_cache();
        }
        count
    }

    pub(super) fn start_api_resources(&mut self) {
        let count = self.populate_api_resources_store();
        let (message, warn) = summary_message(count, self.discovery_warning());
        if warn {
            self.flash_warn(&message);
        } else {
            self.set_flash(message);
        }
    }

    pub(super) fn refresh_api_resources(&mut self) {
        if !self.cluster.connected {
            self.flash_warn("not connected to a cluster");
            return;
        }
        self.store.synced = false;
        self.api_resources_request += 1;
        let request = self.api_resources_request;
        let claim = self.claim_status("refreshing API resources…");
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let epoch = self.context_epoch;
        let generation = self.generation;
        self.tasks.push(tokio::spawn(async move {
            let result = match timeout(DISCOVERY_TIME, crate::k8s::rediscover(&client)).await {
                Ok(Ok(discovery)) => Ok(Box::new(discovery)),
                Ok(Err(error)) => Err(format!("{error:#}")),
                Err(_) => Err("API discovery timed out".into()),
            };
            let _ = tx
                .send(Msg::ApiResourcesRefreshed {
                    epoch,
                    generation,
                    request,
                    claim,
                    result,
                })
                .await;
        }));
    }

    pub(super) fn receive_api_resources_refresh(
        &mut self,
        generation: u64,
        claim: StatusClaim,
        result: Result<Box<crate::k8s::Discovery>, String>,
    ) {
        match result {
            Ok(discovery) => {
                self.cluster.apply_discovery(*discovery);
                self.cluster.add_aliases(&self.user_aliases);
                self.rbac_allowed = None;
                self.refresh_rbac();
                if self.mode == Mode::Command {
                    self.update_suggestions();
                }
                if generation == self.generation && self.api_resources_active() {
                    let count = self.populate_api_resources_store();
                    let (message, warn) = summary_message(count, self.discovery_warning());
                    self.set_claimed_status(claim, message, warn);
                }
            }
            Err(error) => {
                if generation == self.generation && self.api_resources_active() {
                    self.store.synced = true;
                    self.set_claimed_status(claim, format!("API discovery failed: {error}"), true);
                }
            }
        }
    }

    pub(super) fn api_resources_blocks(&mut self, key: &KeyInput) -> bool {
        if !self.api_resources_active() || key.action.is_none_or(|a| ALLOWED.contains(&a)) {
            return false;
        }
        if !self.try_bookmark_key(key.event()) && !self.try_workspace_key(key.event()) {
            self.flash_warn("api-resources lists kinds: ⏎ opens one, r refreshes discovery");
        }
        true
    }

    pub(super) fn drill_into_api_resource(&mut self, obj: &DynamicObject) {
        let field = |name: &str| obj.data[name].as_str().unwrap_or("").to_string();
        let (group, version, kind, plural) = (
            field("group"),
            field("version"),
            field("kind"),
            field("plural"),
        );
        let namespaced = obj.data["namespaced"].as_bool().unwrap_or(true);
        let scalable = obj.data["scalable"].as_bool().unwrap_or(false);
        let target = self
            .cluster
            .discovered_resources()
            .iter()
            .find(|r| {
                r.kind.ar.group == group
                    && r.kind.ar.version == version
                    && r.kind.ar.plural == plural
                    && r.kind.ar.kind == kind
            })
            .map(|r| r.kind.clone())
            .unwrap_or_else(|| Kind {
                ar: ApiResource {
                    api_version: if group.is_empty() {
                        version.clone()
                    } else {
                        format!("{group}/{version}")
                    },
                    group,
                    version,
                    kind,
                    plural: plural.clone(),
                },
                namespaced,
                scalable,
            });
        let title = target.title();
        self.push_frame();
        self.kind_plural = target.ar.plural.to_lowercase();
        let is_namespaced = target.namespaced;
        self.kind = Some(target);
        self.labels = None;
        self.fields = None;
        self.owner = None;
        self.scope_label = None;
        self.filter.clear();
        self.reset_sort();
        self.reset_layout();
        self.table_state.select(Some(0));
        if is_namespaced {
            self.set_flash(format!("↳ {title} in {}", self.namespace_label()));
        } else {
            self.set_flash(format!("↳ {title}"));
        }
        self.start_watch();
    }
}
