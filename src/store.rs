use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use kube::core::{DynamicObject, GroupVersionResource};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StatusClaim(pub(crate) u64);

pub type PvcListingResult = Result<(crate::pvcexplore::Listing, Option<String>), String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossDiffOutcome {
    pub lines: Vec<String>,
    pub identical: bool,
    pub summary: String,
}

#[derive(Debug)]
pub enum RefreshContent {
    Document {
        source: Box<DynamicObject>,
        lines: Vec<String>,
    },
    Explain {
        source: Box<DynamicObject>,
        findings: Vec<crate::explain::Finding>,
        pods: Vec<DynamicObject>,
    },
}

#[derive(Debug)]
pub enum PreviewContent {
    Document(Vec<String>),
    Events(Vec<EventLine>),
    Explain(Vec<crate::explain::Finding>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceUsage {
    pub cpu_milli: i64,
    pub mem_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RbacScope {
    All,
    Plurals(HashSet<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchFailure {
    CredentialsRefused,
    NoResponse,
    Response,
    NeedsInput,
}

pub struct ArgocdReport {
    pub claim: Option<StatusClaim>,
    pub title: String,
    pub source: Option<Box<DynamicObject>>,
    pub subject: Option<crate::argocd::ArgocdSubject>,
    pub destination: crate::argocd::Destination,
    pub findings: Vec<crate::explain::Finding>,
    pub resources: Vec<crate::argocd::ManagedResource>,
    pub following: bool,
}

pub enum Msg {
    RbacReport {
        generation: u64,
        request: u64,
        report: crate::app::rbac::Report,
    },
    Drain {
        claim: StatusClaim,
        message: String,
        done: bool,
        err: bool,
    },
    Reset {
        generation: u64,
    },
    Applied {
        generation: u64,
        key: String,
        obj: Box<DynamicObject>,
    },
    Deleted {
        generation: u64,
        key: String,
    },
    Synced {
        generation: u64,
    },
    WatchError {
        generation: u64,
        error: String,
        failure: WatchFailure,
    },
    WatchRecovered {
        generation: u64,
    },
    WatchPolling {
        generation: u64,
    },
    LogLines {
        generation: u64,
        lines: Vec<String>,
    },
    Metrics {
        generation: u64,
        data: HashMap<String, ResourceUsage>,
        containers: HashMap<String, ResourceUsage>,
    },
    NodePods {
        generation: u64,
        loads: HashMap<String, crate::columns::NodeLoad>,
    },
    PrinterColumns {
        generation: u64,
        resource: GroupVersionResource,
        view: Box<Option<crate::views::View>>,
    },
    ServerTable {
        generation: u64,
        resource: GroupVersionResource,
        update: crate::server_table::Update,
    },
    ServerTableError {
        generation: u64,
        error: String,
    },
    PulseData {
        generation: u64,
        claim: StatusClaim,
        data: Pulse,
    },
    NsResources {
        generation: u64,
        claim: StatusClaim,
        update: crate::app::ns_resources::Update,
    },
    ApiResourcesRefreshed {
        epoch: u64,
        generation: u64,
        request: u64,
        claim: StatusClaim,
        result: Result<Box<crate::k8s::Discovery>, String>,
    },
    XrayData {
        generation: u64,
        claim: StatusClaim,
        items: Vec<XrayItem>,
        warn: Option<String>,
    },
    MetricsError {
        generation: u64,
        error: String,
    },
    Explain {
        epoch: u64,
        generation: u64,
        request: u64,
        claim: StatusClaim,
        title: String,
        source: Option<Box<DynamicObject>>,
        findings: Vec<crate::explain::Finding>,
        pods: Vec<DynamicObject>,
    },
    AdjacentSource {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        source: Box<DynamicObject>,
    },
    Adjacent {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        title: String,
        items: Vec<AdjacentItem>,
        warn: Option<String>,
    },
    AdjacentChildren {
        generation: u64,
        request: u64,
        items: Vec<AdjacentItem>,
        status: String,
        done: bool,
    },
    Gitops {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        title: String,
        source: Option<Box<DynamicObject>>,
        findings: Vec<crate::explain::Finding>,
    },
    Argocd {
        generation: u64,
        request: u64,
        report: ArgocdReport,
    },
    ArgocdCause {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        findings: Vec<crate::explain::Finding>,
    },
    ArgocdChildren {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        ordinal: usize,
        findings: Vec<crate::explain::Finding>,
    },
    PluginOutput {
        run: u64,
        generation: u64,
        claim: StatusClaim,
        title: String,
        lines: Vec<String>,
        action: Option<crate::plugins::ReportAction>,
        warn: Option<String>,
    },
    PluginBulkDone {
        run: u64,
        generation: u64,
        claim: StatusClaim,
        name: String,
        ok: usize,
        failed: Vec<String>,
    },
    Detail {
        generation: u64,
        claim: StatusClaim,
        title: String,
        lines: Vec<String>,
        warn: Option<String>,
    },
    Diff {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        title: String,
        lines: Vec<String>,
        warn: Option<String>,
    },
    CrossDiff {
        epoch: u64,
        generation: u64,
        request: u64,
        claim: StatusClaim,
        title: String,
        result: Result<CrossDiffOutcome, String>,
    },
    ResourceRefresh {
        generation: u64,
        result: Result<RefreshContent, String>,
    },
    DocumentEditRead {
        generation: u64,
        request: u64,
        result: Result<Box<DynamicObject>, String>,
    },
    ResourceEditRead {
        generation: u64,
        epoch: u64,
        request: u64,
        claim: StatusClaim,
        kind: crate::k8s::Kind,
        result: Result<Box<DynamicObject>, String>,
    },
    YamlEditApplied {
        generation: u64,
        claim: StatusClaim,
        from_document: bool,
        result: Result<String, String>,
    },
    SecretEditApplied {
        generation: u64,
        claim: StatusClaim,
        result: Result<String, String>,
    },
    NativeDescribeReady {
        generation: u64,
        claim: StatusClaim,
        result: Result<(Box<DynamicObject>, String), String>,
    },
    DescribeReady {
        generation: u64,
        claim: StatusClaim,
        title: String,
        lines: Vec<String>,
        warn: Option<String>,
    },
    Events {
        generation: u64,
        title: String,
        lines: Vec<EventLine>,
    },
    PreviewReady {
        epoch: u64,
        generation: u64,
        request: u64,
        mode: crate::config::PreviewMode,
        content: PreviewContent,
    },
    TransferProgress {
        generation: u64,
        claim: StatusClaim,
        done: u64,
        total: Option<u64>,
    },
    TransferDone {
        generation: u64,
        claim: StatusClaim,
        result: Result<String, String>,
    },
    Saved {
        generation: u64,
        claim: StatusClaim,
        what: &'static str,
        result: Result<std::path::PathBuf, String>,
    },
    ClipboardCopied {
        generation: u64,
        claim: StatusClaim,
        copied: bool,
        osc52: Option<String>,
        success: String,
        failure: String,
    },
    NamespacePattern {
        generation: u64,
        request: u64,
        pattern: String,
        action: crate::app::NamespacePatternAction,
        result: Result<Vec<String>, String>,
    },
    NamespaceWatch {
        generation: u64,
        namespace: String,
        event: Box<Msg>,
    },
    Namespaces {
        generation: u64,
        request: u64,
        list: Vec<String>,
    },
    Contexts {
        generation: u64,
        list: Vec<String>,
    },
    ContextBadges {
        generation: u64,
        request: u64,
        badges: std::collections::HashMap<String, crate::config::ContextBadge>,
    },
    ContextSwitched {
        generation: u64,
        name: String,
        result: Result<Box<crate::k8s::Cluster>, crate::k8s::ConnectError>,
    },
    Rediscovered {
        epoch: u64,
        request: u64,
        result: Result<Box<crate::k8s::Discovery>, String>,
    },
    CredentialsRenewed {
        attempt: u64,
        result: Result<Box<crate::k8s::ExecClient>, String>,
    },
    PortForwardUpdate,
    ContextRenamed {
        generation: u64,
        claim: StatusClaim,
        old: String,
        new: String,
        result: Result<(), String>,
    },
    Rbac {
        generation: u64,
        ns: String,
        scope: RbacScope,
    },
    LogProviderDiscovered {
        generation: u64,
        provider: Box<crate::providers::LogProvider>,
    },
    DebuggersCleaned {
        generation: u64,
        claim: StatusClaim,
        deleted: usize,
        failed: Vec<String>,
        cleaned: Vec<crate::app::LaunchedNodeDebugger>,
    },
    PvcHelpersCleaned {
        generation: u64,
        claim: StatusClaim,
        deleted: usize,
        failed: Vec<String>,
    },
    PvcTarget {
        generation: u64,
        run: u64,
        namespace: String,
        context: String,
        claim: StatusClaim,
        result: Result<Option<crate::pvcexplore::Mount>, String>,
    },
    PvcRecovery {
        generation: u64,
        run: u64,
        result: Result<crate::pvcexplore::RecoveryPlan, String>,
    },
    PvcListing {
        generation: u64,
        run: u64,
        path: String,
        result: PvcListingResult,
    },
    Bundle {
        generation: u64,
        claim: StatusClaim,
        title: String,
        text: String,
        filename: String,
    },
    BundleSaved {
        generation: u64,
        claim: StatusClaim,
        result: Result<std::path::PathBuf, String>,
    },
    SnapshotSaved {
        generation: u64,
        claim: StatusClaim,
        result: Result<std::path::PathBuf, String>,
    },
    FleetRow {
        generation: u64,
        row: Box<crate::fleet::FleetRow>,
    },
    DirFile {
        generation: u64,
        claim: StatusClaim,
        request: u64,
        title: String,
        result: Result<Vec<String>, String>,
    },
    DirPlan {
        generation: u64,
        claim: StatusClaim,
        request: u64,
        verb: crate::app::dir::DirVerb,
        path: std::path::PathBuf,
        result: Box<Result<crate::app::dir::DirPlan, String>>,
    },
    FindResults {
        generation: u64,
        claim: StatusClaim,
        query: String,
        items: Vec<FindItem>,
        warn: Option<String>,
    },
    Error {
        generation: u64,
        error: String,
    },
    StateWriteFailed {
        id: u64,
        error: String,
    },
    Flash {
        generation: u64,
        claim: StatusClaim,
        message: String,
        err: bool,
    },
    UpdateCheck {
        claim: Option<StatusClaim>,
        result: Result<crate::update::Release, String>,
    },
    Panic(String),
    Notify {
        epoch: u64,
        id: String,
        text: String,
    },
}

#[derive(Clone, Debug)]
pub struct AdjacentItem {
    pub direction: crate::adjacent::Direction,
    pub relation: String,
    pub kind: String,
    pub plural: String,
    pub namespace: Option<String>,
    pub name: String,
    pub object: Box<DynamicObject>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventLine {
    pub text: String,
    pub normal: bool,
}

impl EventLine {
    pub fn status(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            normal: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindItem {
    pub plural: String,
    pub ns: String,
    pub name: String,
}

#[derive(Clone, Default)]
pub struct Pulse {
    pub nodes_ready: usize,
    pub nodes_total: usize,
    pub pods_running: usize,
    pub pods_pending: usize,
    pub pods_failed: usize,
    pub pods_succeeded: usize,
    pub pods_total: usize,
    pub deploys_ready: usize,
    pub deploys_total: usize,
    pub sts_ready: usize,
    pub sts_total: usize,
    pub ds_ready: usize,
    pub ds_total: usize,
    pub jobs_total: usize,
    pub pvc_bound: usize,
    pub pvc_total: usize,
    pub warn: Option<String>,
}

#[derive(Clone)]
pub struct XrayItem {
    pub depth: usize,
    pub kind: String,
    pub name: String,
    pub ns: String,
    pub status: String,
    pub container: Option<String>,
    pub pod: Option<Box<DynamicObject>>,
}

pub fn row_key(obj: &DynamicObject) -> String {
    match (&obj.metadata.namespace, &obj.metadata.name) {
        (Some(ns), Some(name)) => format!("{ns}/{name}"),
        (None, Some(name)) => name.clone(),
        _ => obj
            .metadata
            .uid
            .clone()
            .unwrap_or_else(|| "<unknown>".into()),
    }
}

pub type RowKey = Rc<str>;
pub type Items = FastMap<RowKey, Arc<DynamicObject>>;

pub type FastMap<K, V> = HashMap<K, V, foldhash::fast::RandomState>;
pub type FastSet<T> = std::collections::HashSet<T, foldhash::fast::RandomState>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreMutation {
    Buffered,
    Inserted,
    Updated,
    Removed,
    Unchanged,
}

#[derive(Default)]
pub struct Store {
    items: Items,
    version: u64,
    pending: Option<Items>,
    pub synced: bool,
    namespace_pending: HashMap<String, Items>,
    namespace_ready: HashMap<String, bool>,
    namespace_keys: HashMap<String, HashSet<RowKey>>,
}

impl Store {
    pub fn clear(&mut self) {
        self.version += 1;
        self.items.clear();
        self.namespace_pending.clear();
        self.namespace_ready.clear();
        self.namespace_keys.clear();
        self.pending = None;
        self.synced = false;
    }

    pub fn seed(&mut self, items: Items) {
        self.version += 1;
        self.items = items;
        self.namespace_pending.clear();
        self.namespace_ready.clear();
        self.namespace_keys.clear();
        self.pending = None;
        self.synced = false;
    }

    pub fn take_items(&mut self) -> Items {
        self.version += 1;
        self.namespace_pending.clear();
        self.namespace_ready.clear();
        self.namespace_keys.clear();
        self.pending = None;
        self.synced = false;
        std::mem::take(&mut self.items)
    }

    pub fn begin_reset(&mut self) -> bool {
        self.version += 1;
        self.synced = false;
        if self.items.is_empty() {
            self.pending = None;
            true
        } else {
            self.pending = Some(Items::default());
            false
        }
    }

    pub fn finish_sync(&mut self) -> bool {
        self.version += 1;
        self.synced = true;
        match self.pending.take() {
            Some(fresh) => {
                self.items = fresh;
                true
            }
            None => false,
        }
    }

    pub fn set_namespaces(&mut self, namespaces: &[String]) {
        self.set_partitions(namespaces, |_, obj| obj.metadata.namespace.clone());
    }

    pub fn set_partitions(
        &mut self,
        partitions: &[String],
        partition_of: impl Fn(&str, &DynamicObject) -> Option<String>,
    ) {
        self.namespace_ready = partitions.iter().map(|p| (p.clone(), false)).collect();
        self.namespace_keys = partitions
            .iter()
            .map(|p| (p.clone(), HashSet::new()))
            .collect();
        for (key, obj) in &self.items {
            if let Some(keys) = partition_of(key, obj).and_then(|p| self.namespace_keys.get_mut(&p))
            {
                keys.insert(key.clone());
            }
        }
    }

    pub fn namespace_synced(&self, namespace: &str) -> bool {
        self.namespace_ready
            .get(namespace)
            .copied()
            .unwrap_or(false)
    }

    pub fn begin_namespace_reset(&mut self, namespace: &str) {
        self.version += 1;
        self.synced = false;
        self.namespace_ready.insert(namespace.to_string(), false);
        self.namespace_pending
            .insert(namespace.to_string(), Items::default());
    }

    pub fn finish_namespace_sync(&mut self, namespace: &str) {
        self.version += 1;
        if let Some(fresh) = self.namespace_pending.remove(namespace) {
            let keys = self
                .namespace_keys
                .entry(namespace.to_string())
                .or_default();
            for key in keys.drain() {
                self.items.remove(&key);
            }
            keys.extend(fresh.keys().cloned());
            self.items.extend(fresh);
        }
        self.namespace_ready.insert(namespace.to_string(), true);
        self.synced = self.namespace_ready.values().all(|ready| *ready);
    }

    pub fn apply(&mut self, key: String, obj: DynamicObject) -> StoreMutation {
        self.apply_in(None, key, obj)
    }

    pub fn apply_in(
        &mut self,
        partition: Option<&str>,
        key: String,
        obj: DynamicObject,
    ) -> StoreMutation {
        self.version += 1;
        let key: RowKey = key.into();
        let obj = Arc::new(obj);
        let partition = partition.or(obj.metadata.namespace.as_deref());
        if let Some(pending) = partition.and_then(|p| self.namespace_pending.get_mut(p)) {
            pending.insert(key, obj);
            return StoreMutation::Buffered;
        }
        match &mut self.pending {
            Some(pending) => {
                pending.insert(key, obj);
                StoreMutation::Buffered
            }
            None => {
                if let Some(keys) = partition.and_then(|p| self.namespace_keys.get_mut(p)) {
                    keys.insert(key.clone());
                }
                match self.items.insert(key, obj) {
                    Some(_) => StoreMutation::Updated,
                    None => StoreMutation::Inserted,
                }
            }
        }
    }

    pub fn remove(&mut self, key: &str) -> StoreMutation {
        self.remove_in(None, key)
    }

    pub fn remove_in(&mut self, partition: Option<&str>, key: &str) -> StoreMutation {
        self.version += 1;
        let partition = partition.or_else(|| key.split_once('/').map(|(ns, _)| ns));
        if let Some(pending) = partition.and_then(|p| self.namespace_pending.get_mut(p)) {
            pending.remove(key);
            return StoreMutation::Buffered;
        }
        match &mut self.pending {
            Some(pending) => {
                pending.remove(key);
                StoreMutation::Buffered
            }
            None => {
                if let Some(keys) = partition.and_then(|p| self.namespace_keys.get_mut(p)) {
                    keys.remove(key);
                }
                match self.items.remove(key) {
                    Some(_) => StoreMutation::Removed,
                    None => StoreMutation::Unchanged,
                }
            }
        }
    }

    pub fn latest(&self, key: &str) -> Option<&Arc<DynamicObject>> {
        self.latest_in(None, key)
    }

    pub fn latest_in(&self, partition: Option<&str>, key: &str) -> Option<&Arc<DynamicObject>> {
        partition
            .or_else(|| key.split_once('/').map(|(ns, _)| ns))
            .and_then(|p| self.namespace_pending.get(p))
            .and_then(|p| p.get(key))
            .or_else(|| {
                self.pending
                    .as_ref()
                    .and_then(|p| p.get(key))
                    .or_else(|| self.items.get(key))
            })
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&DynamicObject> {
        self.items.get(key).map(AsRef::as_ref)
    }

    pub(crate) fn shared(&self, key: &str) -> Option<Arc<DynamicObject>> {
        self.items.get(key).cloned()
    }

    pub fn key(&self, key: &str) -> Option<&RowKey> {
        self.items.get_key_value(key).map(|(key, _)| key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&RowKey, &DynamicObject)> {
        self.items.iter().map(|(k, v)| (k, v.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(name: &str) -> DynamicObject {
        serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": name, "namespace": "default" },
        }))
        .expect("pod fixture")
    }

    #[test]
    fn every_mutation_advances_the_version() {
        fn advanced(store: &Store, last: &mut u64, what: &str) {
            assert!(
                store.version() > *last,
                "{what} must advance the store version ({} -> {})",
                *last,
                store.version()
            );
            *last = store.version();
        }

        let mut store = Store::default();
        let mut last = store.version();

        store.apply("default/a".into(), pod("a"));
        advanced(&store, &mut last, "apply");

        store.remove("default/a");
        advanced(&store, &mut last, "remove");

        store.remove("default/gone");
        advanced(&store, &mut last, "remove (no such key)");

        let mut seeded = Items::default();
        seeded.insert(Rc::from("default/b"), Arc::new(pod("b")));
        store.seed(seeded);
        advanced(&store, &mut last, "seed");

        assert!(!store.begin_reset(), "seeded store buffers the relist");
        advanced(&store, &mut last, "begin_reset");

        store.apply("default/c".into(), pod("c"));
        advanced(&store, &mut last, "apply (buffered during relist)");

        assert!(store.finish_sync(), "the buffered set is swapped in");
        advanced(&store, &mut last, "finish_sync");

        store.take_items();
        advanced(&store, &mut last, "take_items");

        store.clear();
        advanced(&store, &mut last, "clear");
    }
}
