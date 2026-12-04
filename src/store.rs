//! In-memory store of the currently-watched resource set.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use kube::core::{DynamicObject, GroupVersionResource};

/// Identity of an asynchronous operation's claim on the shared status bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StatusClaim(pub(crate) u64);

/// One remote directory read, or why there isn't one. Named because the
/// tuple inside the `Result` would otherwise need a type-complexity waiver
/// every time it is written out.
pub type PvcListingResult = Result<(crate::pvcexplore::Listing, Option<String>), String>;

/// Rendered lines and status summary for a completed cross-context `:diff`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossDiffOutcome {
    pub lines: Vec<String>,
    pub identical: bool,
    pub summary: String,
}

/// Content returned by a resource view refresh.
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

/// Content delivered asynchronously for the live preview split pane.
#[derive(Debug)]
pub enum PreviewContent {
    Document(Vec<String>),
    Events(Vec<EventLine>),
    Explain(Vec<crate::explain::Finding>),
}

/// What a failed watch request ran into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchFailure {
    /// The server refused the client's credentials: an Unauthorized
    /// response, or a TLS alert against its certificate.
    CredentialsRefused,
    /// No API response arrived, as when the connection or TLS handshake
    /// fails.
    NoResponse,
    /// The API server answered with an error, such as a forbidden resource.
    Response,
    /// The exec auth plugin wanted terminal input, such as an MFA code.
    NeedsInput,
}

/// One gathered Argo CD view, carried by [`Msg::Argocd`].
pub struct ArgocdReport {
    /// `None` for the quiet re-read that follows a running sync.
    pub claim: Option<StatusClaim>,
    pub title: String,
    /// `None` when the read failed, and `findings` then holds the error.
    pub source: Option<Box<DynamicObject>>,
    /// The resolved Application or ApplicationSet this report describes,
    /// whether opened directly or via a managed resource's tracking metadata.
    pub subject: Option<crate::argocd::ArgocdSubject>,
    pub destination: crate::argocd::Destination,
    pub findings: Vec<crate::explain::Finding>,
    /// Kept so an expansion can resolve a managed resource in its own API
    /// group; a plural on its own is ambiguous across groups.
    pub resources: Vec<crate::argocd::ManagedResource>,
    /// A sync is requested or running, so the view keeps re-reading.
    pub following: bool,
}

/// Messages flowing from watch tasks to the UI loop. Tagged with a
/// `generation` so messages from a superseded watch can be discarded.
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
    /// RBAC refused the watch but allows the list, so the view is now kept
    /// current by a list every [`crate::k8s::POLL_INTERVAL`] instead.
    WatchPolling {
        generation: u64,
    },
    LogLines {
        generation: u64,
        lines: Vec<String>,
    },
    /// Point-in-time usage snapshot from the metrics API, keyed by "ns/name"
    /// (pods) or "name" (nodes) -> (cpu millicores, memory bytes).
    Metrics {
        generation: u64,
        data: HashMap<String, (i64, i64)>,
        /// Per-container usage keyed by `namespace/pod/container`.
        containers: HashMap<String, (i64, i64)>,
    },
    /// Pod count and committed requests and limits per node from the pods
    /// poll on the nodes view, keyed by node name. Counts non-terminated pods,
    /// mirroring `kubectl describe node`.
    NodePods {
        generation: u64,
        loads: HashMap<String, crate::columns::NodeLoad>,
    },
    /// CRD `additionalPrinterColumns` fallback for an API resource,
    /// fetched off-thread (`None` = CRD had nothing usable for the version).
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
    /// A count for the `:ns-resources` view, gathered off-thread.
    NsResources {
        generation: u64,
        claim: StatusClaim,
        update: crate::app::ns_resources::Update,
    },
    /// Fresh API discovery triggered from `:api-resources` (`r`).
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
        /// A list that failed during the gather — the tree may be incomplete.
        warn: Option<String>,
    },
    /// The metrics poll loop failed (a broken metrics-server, not an absent
    /// one — an absent API never starts the loop). Cleared by the next
    /// successful [`Msg::Metrics`].
    MetricsError {
        generation: u64,
        error: String,
    },
    /// Findings for the explain-unhealthy view, gathered off-thread.
    Explain {
        epoch: u64,
        generation: u64,
        request: u64,
        claim: StatusClaim,
        title: String,
        source: Option<Box<DynamicObject>>,
        findings: Vec<crate::explain::Finding>,
        /// The pods the findings point at, so `l` can resolve containers.
        pods: Vec<DynamicObject>,
    },
    /// Current source data for an adjacent lookup.
    AdjacentSource {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        source: Box<DynamicObject>,
    },
    /// The objects connected to the selection, for the adjacent view.
    Adjacent {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        title: String,
        items: Vec<AdjacentItem>,
        /// A read that failed — the list may be incomplete.
        warn: Option<String>,
    },
    AdjacentChildren {
        generation: u64,
        request: u64,
        items: Vec<AdjacentItem>,
        status: String,
        done: bool,
    },
    /// Reconciliation-chain findings for the GitOps view, gathered off-thread.
    Gitops {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        title: String,
        source: Option<Box<DynamicObject>>,
        findings: Vec<crate::explain::Finding>,
    },
    /// Application state and managed resources for the Argo CD view, gathered
    /// off-thread. `destination` travels with the findings so the view can say
    /// where the managed objects live when they are not in this cluster.
    Argocd {
        generation: u64,
        request: u64,
        report: ArgocdReport,
    },
    /// What is making an Application unhealthy, found by walking its managed
    /// resources when its own status does not say.
    ArgocdCause {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        findings: Vec<crate::explain::Finding>,
    },
    /// Descendants of one managed resource in the Argo CD view, found by
    /// walking `ownerReferences` down from it. Inserted under the row that
    /// asked for them.
    ArgocdChildren {
        generation: u64,
        request: u64,
        claim: StatusClaim,
        /// Position in `status.resources[]` of the row that was expanded.
        ordinal: usize,
        findings: Vec<crate::explain::Finding>,
    },
    /// Captured output of an `output = "popup"` plugin run.
    PluginOutput {
        run: u64,
        generation: u64,
        claim: StatusClaim,
        title: String,
        lines: Vec<String>,
        action: Option<crate::plugins::ReportAction>,
        /// Set when the plugin failed or timed out (a nonzero exit, stderr).
        warn: Option<String>,
    },
    /// Completion notice for an `output = "background"` plugin run (single or
    /// bulk): how many jobs succeeded and the failures (label + reason).
    PluginBulkDone {
        run: u64,
        generation: u64,
        claim: StatusClaim,
        name: String,
        ok: usize,
        failed: Vec<String>,
    },
    /// A command result shown as a document.
    Detail {
        generation: u64,
        claim: StatusClaim,
        title: String,
        lines: Vec<String>,
        warn: Option<String>,
    },
    /// Like [`Msg::Detail`], but the lines are a unified diff and open in the
    /// diff view.
    Diff {
        generation: u64,
        /// The rollback preview request this answers; only the latest opens.
        request: u64,
        claim: StatusClaim,
        title: String,
        lines: Vec<String>,
        warn: Option<String>,
    },
    /// Result of an off-thread cross-context `:diff @<context> [namespace]`.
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
    /// The displayed object read again before `e` opens it in the editor.
    DocumentEditRead {
        generation: u64,
        request: u64,
        result: Result<Box<DynamicObject>, String>,
    },
    /// The selected table object read live before native YAML `e` opens `$EDITOR`.
    ResourceEditRead {
        generation: u64,
        epoch: u64,
        request: u64,
        claim: StatusClaim,
        kind: crate::k8s::Kind,
        result: Result<Box<DynamicObject>, String>,
    },
    /// The replace request from native YAML `edit` finished.
    YamlEditApplied {
        generation: u64,
        claim: StatusClaim,
        from_document: bool,
        result: Result<String, String>,
    },
    /// The patch from the decoded Secret editor finished.
    SecretEditApplied {
        generation: u64,
        claim: StatusClaim,
        result: Result<String, String>,
    },
    /// Native describe keeps the fresh object for subsequent refresh/decoded views.
    NativeDescribeReady {
        generation: u64,
        claim: StatusClaim,
        result: Result<(Box<DynamicObject>, String), String>,
    },
    /// The initial describe result, tied to the request that opened the view.
    DescribeReady {
        generation: u64,
        claim: StatusClaim,
        title: String,
        lines: Vec<String>,
        warn: Option<String>,
    },
    /// Live Event rows for the selected object.
    Events {
        generation: u64,
        title: String,
        lines: Vec<EventLine>,
    },
    /// Asynchronously gathered content for the live preview split pane.
    /// Tagged with `epoch`, `generation`, and `request` so stale fetches
    /// from another context, view, or cursor position are discarded.
    PreviewReady {
        epoch: u64,
        generation: u64,
        request: u64,
        mode: crate::config::PreviewMode,
        content: PreviewContent,
    },
    /// How far a background `kubectl cp` has got: bytes that have landed at
    /// the destination, and the source's total when anything could measure
    /// it. Sent repeatedly for one copy, and never after its `TransferDone`.
    TransferProgress {
        generation: u64,
        claim: StatusClaim,
        done: u64,
        total: Option<u64>,
    },
    /// Result of a background `kubectl cp` transfer (`t` on a pod): a
    /// "copied …" summary, or kubectl's error.
    TransferDone {
        generation: u64,
        claim: StatusClaim,
        result: Result<String, String>,
    },
    /// Result of an off-thread log or document save.
    Saved {
        generation: u64,
        claim: StatusClaim,
        what: &'static str,
        result: Result<std::path::PathBuf, String>,
    },
    /// Result of an off-thread clipboard copy.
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
    /// Namespace list for the switcher, fetched off-thread.
    Namespaces {
        generation: u64,
        request: u64,
        list: Vec<String>,
    },
    /// Kubeconfig context names for the switcher, fetched off-thread.
    Contexts {
        generation: u64,
        list: Vec<String>,
    },
    /// Each listed context's `[context_badge]`, resolved off-thread from its
    /// override files after [`Msg::Contexts`].
    ContextBadges {
        generation: u64,
        /// The picker request this answers; a newer request drops it.
        request: u64,
        badges: std::collections::HashMap<String, crate::config::ContextBadge>,
    },
    /// Result of an off-thread context switch (rebuilds client + discovery).
    ContextSwitched {
        generation: u64,
        name: String,
        result: Result<Box<crate::k8s::Cluster>, crate::k8s::ConnectError>,
    },
    /// Result of the API discovery a `:` lookup miss started. Tagged with the
    /// context epoch so a result can't land on a different cluster, and with
    /// its request so a superseded run is dropped.
    Rediscovered {
        epoch: u64,
        request: u64,
        result: Result<Box<crate::k8s::Discovery>, String>,
    },
    /// Result of re-running the exec plugin for an expiring client
    /// certificate, for renewal `attempt`.
    CredentialsRenewed {
        attempt: u64,
        result: Result<Box<crate::k8s::ExecClient>, String>,
    },
    /// A native background port-forward changed live state (`active`,
    /// `reconnecting`, `error`, or exited); prompts the UI loop to reconcile.
    PortForwardUpdate,
    /// Result of an off-thread `kubectl config rename-context` (`r` in the
    /// context switcher).
    ContextRenamed {
        generation: u64,
        claim: StatusClaim,
        old: String,
        new: String,
        result: Result<(), String>,
    },
    /// Resource plurals the user may `list`, computed for namespace `ns`
    /// (empty = cluster default). Dropped if the active namespace has since
    /// changed. "*" = all.
    Rbac {
        generation: u64,
        ns: String,
        allowed: std::collections::HashSet<String>,
    },
    /// A log provider autodiscovered in the cluster (no `[providers.logs]`
    /// url configured), cached so later `L` presses skip the service lookup.
    /// Tagged with the view generation: a context switch invalidates it.
    LogProviderDiscovered {
        generation: u64,
        provider: Box<crate::providers::LogProvider>,
    },
    /// Result of a `:debug-clean` node-debugger cleanup: how many pods were
    /// deleted, any per-pod failures (`ns/name: reason`), and which tracked
    /// debugger entries finished cleanly so failed entries stay tracked.
    DebuggersCleaned {
        generation: u64,
        claim: StatusClaim,
        deleted: usize,
        failed: Vec<String>,
        cleaned: Vec<crate::app::LaunchedNodeDebugger>,
    },
    /// Result of a `:pvc-clean` sweep for leftover PVC-explore helper pods.
    PvcHelpersCleaned {
        generation: u64,
        claim: StatusClaim,
        deleted: usize,
        failed: Vec<String>,
    },
    /// The pod a PVC can be browsed through, resolved off-thread. `Ok(None)`
    /// means nothing running mounts the claim — the cue to offer a helper pod.
    PvcTarget {
        generation: u64,
        /// Matched against the browser's own counter so a resolve for a claim
        /// the user has already navigated away from is dropped.
        run: u64,
        /// Namespace the resolve ran in, so a helper pod that arrives after
        /// the browser moved on can still be deleted rather than leaked.
        namespace: String,
        /// Context it ran against. A `:ctx` switch bumps the generation *and*
        /// swaps the client, so a late helper is only safe to delete when this
        /// still names the cluster it was created in.
        context: String,
        claim: StatusClaim,
        result: Result<Option<crate::pvcexplore::Mount>, String>,
    },
    PvcRecovery {
        generation: u64,
        run: u64,
        result: Result<crate::pvcexplore::RecoveryPlan, String>,
    },
    /// One directory listing for the remote pane of the PVC browser.
    PvcListing {
        generation: u64,
        run: u64,
        path: String,
        /// The listing, plus a warning when `ls` produced it but could not
        /// stat every entry in it.
        result: PvcListingResult,
    },
    /// An assembled diagnostic bundle (`:bundle`), ready to preview and save.
    Bundle {
        generation: u64,
        claim: StatusClaim,
        title: String,
        text: String,
        /// Suggested filename for `:bundle-save`.
        filename: String,
    },
    /// Result of writing a bundle to disk (`:bundle-save`).
    BundleSaved {
        generation: u64,
        claim: StatusClaim,
        result: Result<std::path::PathBuf, String>,
    },
    /// Result of writing a snapshot to disk (`:snapshot`).
    SnapshotSaved {
        generation: u64,
        claim: StatusClaim,
        result: Result<std::path::PathBuf, String>,
    },
    /// One context's summary for the fleet dashboard (`:fleet`), arriving
    /// independently so a slow context never blocks the rest.
    FleetRow {
        generation: u64,
        row: Box<crate::fleet::FleetRow>,
    },
    /// A `:dir` manifest file read off-thread for the detail viewer.
    DirFile {
        generation: u64,
        claim: StatusClaim,
        /// Matched against the browser's current request; older ones drop.
        request: u64,
        title: String,
        result: Result<Vec<String>, String>,
    },
    /// A `:dir` selection rendered for apply (with its diff) or delete.
    DirPlan {
        generation: u64,
        claim: StatusClaim,
        /// Matched against the browser's current request; older ones drop.
        request: u64,
        verb: crate::app::dir::DirVerb,
        path: std::path::PathBuf,
        result: Box<Result<crate::app::dir::DirPlan, String>>,
    },
    /// Results of a `:find <text>` sweep across kinds.
    FindResults {
        generation: u64,
        claim: StatusClaim,
        query: String,
        items: Vec<FindItem>,
        /// Kinds that failed to list — the results may be incomplete.
        warn: Option<String>,
    },
    Error {
        generation: u64,
        error: String,
    },
    /// A generation-independent persistent UI-state write failed. The id lets
    /// the UI acknowledge that it actually handled the notice; merely putting
    /// it in the event channel is not delivery during shutdown.
    StateWriteFailed {
        id: u64,
        error: String,
    },
    /// A background action (delete, restart, scale, drain, helm op, …)
    /// finished; replaces its "…ing" progress flash with a result. Also
    /// carries `:can-i` verdicts, which are the same thing: a one-line answer
    /// from an off-thread task.
    Flash {
        generation: u64,
        claim: StatusClaim,
        message: String,
        /// Render in the error style. This covers both action failures and a
        /// `:can-i` denial, which is an answer rather than a watch error but
        /// still wants to read as a "no".
        err: bool,
    },
    /// Result of an update check. `claim` is set for `:check-update`, which
    /// reports every outcome; the startup check only reports a newer release.
    UpdateCheck {
        claim: Option<StatusClaim>,
        result: Result<crate::update::Release, String>,
    },
    /// A panic in a background task, reported by the process panic hook.
    /// Deliberately generation-free: it must surface no matter which view is
    /// current.
    Panic(String),
    /// A state change on a `:notify`-watched object. The notification epoch
    /// survives view changes but invalidates messages from a previous context.
    Notify {
        epoch: u64,
        id: String,
        text: String,
    },
}

/// One row of the adjacent view: an object connected to the selection, with
/// the object itself so `y`/`d` need no second read.
#[derive(Clone, Debug)]
pub struct AdjacentItem {
    pub direction: crate::adjacent::Direction,
    /// How it relates: `owned by`, `owns`, `mounts`, `runs on`.
    pub relation: String,
    pub kind: String,
    /// Resource name for navigation and describe, including its API group.
    pub plural: String,
    pub namespace: Option<String>,
    pub name: String,
    pub object: Box<DynamicObject>,
}

/// One line of the live events document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventLine {
    pub text: String,
    /// Whether the line is an Event of type `Normal`, which the events view's
    /// faults filter hides. Headers and status lines are never `Normal`.
    pub normal: bool,
}

impl EventLine {
    /// A header or status line, which the faults filter always shows.
    pub fn status(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            normal: false,
        }
    }
}

/// One hit from the global fuzzy find (`:find <text>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindItem {
    pub plural: String,
    pub ns: String,
    pub name: String,
}

/// Cluster-health snapshot for the pulse dashboard.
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
    /// A list that failed during the gather — the tiles above under-count.
    pub warn: Option<String>,
}

/// A flattened node in the xray tree (owner → children → containers).
#[derive(Clone)]
pub struct XrayItem {
    pub depth: usize,
    pub kind: String,
    pub name: String,
    pub ns: String,
    pub status: String,
    /// Set when this row is a container leaf (its pod is `name`).
    pub container: Option<String>,
    /// The pod behind a pod row, so `l` can resolve its containers.
    pub pod: Option<Box<DynamicObject>>,
}

/// Stable identity for a resource row.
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

/// The store's object map. Objects are behind an `Arc` because they are
/// genuinely shared: the live store, the view-cache snapshot for the same
/// scope, and `prev_revisions` all want the same bytes. Cloning used to mean
/// deep-copying a whole `serde_json::Value` per object — the single largest
/// contributor to RSS and to per-event cost. Nothing mutates an object once
/// stored (`apply` replaces wholesale), so sharing is safe.
pub type RowKey = Rc<str>;
pub type Items = FastMap<RowKey, Arc<DynamicObject>>;

/// The hasher for maps keyed by cluster data — row keys, cell caches, sort
/// keys. The default `SipHash` is chosen to make hash flooding infeasible for
/// keys an attacker supplies; a filter keystroke rehashes every row key in the
/// store, so that costs real frame time here.
///
/// `foldhash`'s randomized state keeps a per-process seed, so a collision set
/// cannot be precomputed against the binary. What it drops is the guarantee
/// against an adversary who can both observe timing and choose keys — and here
/// the keys are `namespace/name` of objects the API server already accepted,
/// read by a user who is authenticated to that cluster and is watching those
/// objects deliberately. Anything that could flood these maps could already
/// exhaust them by simply creating objects.
///
/// Config, theme and registry maps keep the standard hasher: they are built
/// once from local files and never sit in a hot path.
pub type FastMap<K, V> = HashMap<K, V, foldhash::fast::RandomState>;
pub type FastSet<T> = std::collections::HashSet<T, foldhash::fast::RandomState>;

/// How a store operation affected the rows currently visible to the UI.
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
    /// Bumped by every mutation. Lets a derived view (the Helm latest-revision
    /// dedup) cache its result and reuse it across rebuilds that were staled
    /// by a filter or sort change rather than by the store moving.
    version: u64,
    /// Fresh rows accumulating during a (re)list while `items` still shows the
    /// previous set — a cached view snapshot or the pre-relist state. Swapped
    /// in wholesale on `Synced`, so stale rows are replaced atomically instead
    /// of the table blanking out while the initial list streams in.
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

    /// Replace the contents with a cached snapshot from a previous visit to
    /// this view — shown (unsynced) until the new watch's initial list lands.
    pub fn seed(&mut self, items: Items) {
        self.version += 1;
        self.items = items;
        self.namespace_pending.clear();
        self.namespace_ready.clear();
        self.namespace_keys.clear();
        self.pending = None;
        self.synced = false;
    }

    /// Move the items out (for stashing in the view cache), leaving the store
    /// empty.
    pub fn take_items(&mut self) -> Items {
        self.version += 1;
        self.namespace_pending.clear();
        self.namespace_ready.clear();
        self.namespace_keys.clear();
        self.pending = None;
        self.synced = false;
        std::mem::take(&mut self.items)
    }

    /// Handle a watch (re)list starting. With rows on screen (a seeded cache
    /// snapshot, or an established watch relisting) the incoming list is
    /// buffered so they stay visible until `finish_sync` swaps it in; an empty
    /// store keeps the old behavior of applying rows as they stream in.
    /// Returns whether the visible items were cleared.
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

    /// Mark the initial list complete, swapping in the buffered rows if a
    /// reset was in progress. Returns whether a swap replaced the visible set.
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

    /// Split the store into independently synced partitions, one per watch.
    /// `partition_of` assigns the rows already shown (a seeded snapshot) to
    /// their partition, so each partition's sync can replace its own rows.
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

    /// [`Self::apply`] for a row from the watch behind `partition`; `None`
    /// takes the partition from the object's namespace.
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

    /// [`Self::remove`] for a row from the watch behind `partition`; `None`
    /// takes the partition from the key's namespace.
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

    /// The newest known version of `key`: the in-flight buffered one during a
    /// reset, else the visible one. Used as the "previous version" for
    /// timeline diffs, where [`Self::get`]'s stale visible copy would be wrong
    /// if the same object came through the buffer twice.
    pub fn latest(&self, key: &str) -> Option<&Arc<DynamicObject>> {
        self.latest_in(None, key)
    }

    /// [`Self::latest`] for a row from the watch behind `partition`.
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

    /// Monotonic mutation counter — see [`Self::version`]'s field docs.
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

    /// Every mutating path must advance the counter, because the Helm
    /// latest-revision dedup is cached against it: a path that changed `items`
    /// without bumping would leave that cache selecting rows for a store it no
    /// longer describes. `items` is private and hands out no `&mut`, so these
    /// seven methods are the complete set of ways it can change.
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

        // Conservative: a remove that matched nothing still bumps. Over-
        // bumping only costs a recompute; under-bumping serves stale rows.
        store.remove("default/gone");
        advanced(&store, &mut last, "remove (no such key)");

        let mut seeded = Items::default();
        seeded.insert(Rc::from("default/b"), Arc::new(pod("b")));
        store.seed(seeded);
        advanced(&store, &mut last, "seed");

        // Non-empty store, so this buffers rather than clearing.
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
