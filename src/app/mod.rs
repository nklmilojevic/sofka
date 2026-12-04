//! Application state and input handling.
//!
//! Navigation is a breadcrumb stack: `:cmd` pushes a fresh root view, `enter`
//! drills into a child (workload -> pods, pod -> containers, namespace ->
//! re-scope the previous view), and `esc` pops back.

use std::borrow::Cow;
use std::cell::{Ref, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::keymap::{Action, KeyInput, Keymap};
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{
    Api, DeleteParams, ListParams, LogParams, Patch, PatchParams, PostParams, PropagationPolicy,
};
use kube::core::{DynamicObject, GroupVersionResource, TypeMeta};
use kube::discovery::ApiResource;
use kube::runtime::{utils::Backoff, watcher};
use ratatui::widgets::{ListState, TableState};
use serde_json::{Value, json};
use tokio::sync::mpsc::Sender;
use tokio::task::JoinHandle;
use unicode_width::UnicodeWidthStr;

use crate::k8s::{Cluster, Kind};
use crate::store::{
    EventLine, Msg, Pulse, RowKey, StatusClaim, Store, StoreMutation, WatchFailure, XrayItem,
    row_key,
};

pub use actions::{AppliedConfig, ConfigApplyMode};
pub(crate) use guardrails::ConfirmLevel;
pub use pvcexplore::{Pane, PvcExplore, PvcIntent};
pub(crate) use transfer::TransferProgress;
// Only the renderer's own test names an anchor; the app builds them inside
// `transfer` and hands out `pane_transfers`.
#[cfg(test)]
pub(crate) use transfer::TransferAnchor;

impl App {
    pub fn terminal_title(&self) -> Option<String> {
        self.terminal_title.then(|| {
            let namespace = if self.namespace.is_empty() {
                "all"
            } else {
                &self.namespace
            };
            format!("sofka: {}/{namespace}", self.cluster.context)
                .chars()
                .filter(|c| !c.is_control())
                .collect()
        })
    }

    /// Drain a queued OSC 52 clipboard sequence so the main loop emits it
    /// serially with terminal output rather than racing from a worker thread.
    pub fn take_osc52(&mut self) -> Option<String> {
        self.pending_osc52.take()
    }

    /// Mark the row ordering stale without touching the store — the shape of a
    /// filter keystroke or a sort toggle. `invalidate_rows` is `pub(super)`;
    /// this exposes it to `benchsupport` under the bench feature only, rather
    /// than widening it for the shipped binary.
    #[cfg(feature = "bench")]
    pub fn bench_invalidate_rows(&self) {
        self.invalidate_rows();
    }

    #[cfg(feature = "bench")]
    pub fn bench_refresh_view_spec(&mut self) {
        self.refresh_view_spec();
    }
}

/// Larger cap used while autoscroll is paused: we stop trimming so the line
/// indices don't shift under the frozen view (which would make it appear to
/// resume scrolling). Only a runaway firehose during a very long pause hits
/// this; resuming follow trims back to the configured `[logs] buffer`.
const MAX_LOG_LINES_PAUSED: usize = 100_000;

/// Lines one page key moves in a document view.
const DOCUMENT_PAGE: usize = 20;

/// Log streams batch lines before sending them through the UI channel. This
/// avoids one wake-up/message per line under high-volume workloads while still
/// flushing quickly for low-volume logs.
const LOG_BATCH_LINES: usize = 64;
const LOG_BATCH_MS: u64 = 50;

/// Initial status-bar hint. Unlike transient action results, this stays visible
/// until another interaction replaces it.
const WELCOME_FLASH: &str =
    "Welcome to sofka — ':' resource · enter drill · d describe · l logs · ? help";

/// How long a finished, successful flash stays on screen before the 1s tick
/// clears it (see [`App::expire_flash`]).
const FLASH_TTL: std::time::Duration = std::time::Duration::from_secs(8);

/// The ArgoCD CRD group. Used to disambiguate the very generic `applications`
/// and `applicationsets` plurals — only `argoproj.io` kinds get the `t` menu.
const ARGOCD_GROUP: &str = "argoproj.io";

/// The flux-operator CRD group (ResourceSet, ResourceSetInputProvider,
/// FluxInstance). These kinds pause through an annotation, not `spec.suspend`.
const FLUX_OPERATOR_GROUP: &str = "fluxcd.controlplane.io";

/// The tofu-controller CRD group (Terraform). Its plural is generic enough
/// that only this group gets the Flux handling.
const TOFU_CONTROLLER_GROUP: &str = "infra.contrib.fluxcd.io";

/// Items in the Flux action menu (`t`), in display order. Deliberately a menu
/// — not a single-key toggle — so suspending something always takes an
/// explicit, visible choice rather than one accidental keystroke. "Reconcile
/// now" patches the same `reconcile.fluxcd.io/requestedAt` annotation the
/// `flux reconcile` CLI uses, shared by every controller in the toolkit.
pub const FLUX_MENU_ITEMS: &[&str] = &["Suspend", "Resume", "Reconcile now", "Cancel"];

/// The Flux menu for kinds whose controller honours `reconcile.fluxcd.io/forceAt`:
/// HelmRelease, ResourceSetInputProvider, and FluxInstance.
pub const FLUX_FORCE_MENU_ITEMS: &[&str] = &[
    "Suspend",
    "Resume",
    "Reconcile now",
    "Force reconcile",
    "Cancel",
];

/// Items in the CronJob action menu (`t`), in display order. "Trigger now"
/// creates a Job from the CronJob's jobTemplate the same way `kubectl create
/// job --from=cronjob/…` does; Suspend/Resume patch `spec.suspend` exactly
/// like the Flux menu (CronJobs share the field).
pub const CRONJOB_MENU_ITEMS: &[&str] = &["Trigger now", "Suspend", "Resume", "Cancel"];

/// Items in the ArgoCD Application action menu (`t`), in display order. "Suspend"
/// disables auto-sync by removing `spec.syncPolicy.automated` and stashing the
/// original value (including `prune`/`selfHeal`/`allowEmpty`) as a base64
/// annotation; "Resume" restores it from the annotation, or defaults to an
/// empty `automated: {}` when the annotation is absent. "Refresh" and "Hard
/// refresh" set the `argocd.argoproj.io/refresh` annotation, which the
/// controller clears after re-comparing against Git. "Sync now" patches
/// the top-level `operation` field, which the ArgoCD application controller
/// picks up — the same mechanism the `argocd app sync` API endpoint uses.
/// Like that endpoint, an Application whose operation is still pending or
/// running is refused. "Sync with prune" sets `prune: true` on that
/// operation, so resources no longer in Git are deleted, and asks for
/// confirmation first. No `argocd` binary.
pub const ARGOCD_MENU_ITEMS: &[&str] = &[
    "Suspend",
    "Resume",
    "Refresh",
    "Hard refresh",
    "Sync now",
    "Sync with prune",
    "Cancel",
];

/// Items in the ArgoCD ApplicationSet action menu (`t`). Suspend/Resume
/// toggle `spec.syncPolicy.applicationsSync`. There is no `none`/`disabled`
/// mode — suspend sets it to `create-only` (stops updates/deletes of existing
/// child Applications) and stashes the original value as a base64 annotation;
/// resume restores it from the annotation, or defaults to `"sync"`. There is
/// no "Sync now" — ApplicationSet has no `operation` field; it generates
/// Applications on its own schedule, and syncing those individually is an
/// Application-level action.
pub const ARGOCD_APPSET_MENU_ITEMS: &[&str] = &["Suspend", "Resume", "Cancel"];

/// Items in the ArgoCD selective-sync menu (`s` in `:argocd`), targeting
/// specific managed resources in the current Application via
/// `operation.sync.resources`.
pub const ARGOCD_SELECTIVE_MENU_ITEMS: &[&str] =
    &["Sync selected", "Sync selected with prune", "Cancel"];

/// Items in the pod file-transfer menu (`t` on a pod), in display order. Both
/// directions shell out to `kubectl cp` (which needs `tar` in the container),
/// prompting for the source and destination paths.
pub const TRANSFER_MENU_ITEMS: &[&str] = &["Download from pod", "Upload to pod", "Cancel"];

/// An asynchronous operation's ownership of the shared status bar.
#[derive(Debug)]
pub(super) struct ActiveStatusClaim {
    claim: StatusClaim,
    /// Exact text currently displayed for this claim, including a background
    /// message that is only borrowing the bar.
    text: String,
    /// The owner still has a result to deliver. If borrowed transient text
    /// expires first, preserve the claim against an empty bar.
    pending: bool,
}

/// External Secrets Operator kinds that honour the `force-sync` annotation to
/// trigger an immediate secret refresh. Both are namespaced; the cluster-scoped
/// `ClusterExternalSecret` is deliberately left out so the namespaced patch
/// path stays correct.
const EXTERNAL_SECRET_KINDS: &[&str] = &["externalsecrets", "pushsecrets"];

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Mode {
    Table,
    Command,
    Filter,
    Detail,
    Logs,
    LogFilter,
    /// Typing a search query for a single-document view (YAML/describe, diff,
    /// events, help) — the doc-view counterpart of [`Mode::LogFilter`].
    DocFilter,
    Help,
    Namespaces,
    Contexts,
    /// Fuzzy sort-column picker (`S`).
    SortPicker,
    /// Fuzzy field picker over the selected row's cells (`Y`): pick a column
    /// value to copy to the clipboard.
    CopyPicker,
    Containers,
    SetImage,
    Drain,
    Confirm,
    Prompt,
    Pulse,
    Xray,
    Rbac,
    /// Deterministic "why is this unhealthy?" explanation for the selection.
    Explain,
    /// Session-local state-change history for the selection.
    Timeline,
    /// Flux GitOps ownership + reconciliation chain for the selection.
    Gitops,
    /// Argo CD Application sync/health state and the objects it manages.
    Argocd,
    /// The objects directly connected to the selection (`u`).
    Adjacent,
    Diff,
    Events,
    FluxMenu,
    /// Download-or-upload choice for a pod file transfer (`t` on a pod).
    TransferMenu,
    PortForwards,
    Skins,
    /// Browsing saved snapshots (`:snapshots`).
    Snapshots,
    /// Cross-context fleet health dashboard (`:fleet`).
    Fleet,
    /// Global fuzzy-find results picker (`:find <text>`).
    Find,
    /// Split-pane PVC browser (`x` on a PVC): local files on the left, the
    /// volume's contents on the right.
    PvcExplore,
    /// Local manifest browser (`:dir [path]`).
    Dir,
    /// Port-forward target picker (`f` on a pod/service): lists the object's
    /// declared ports for single-select, plus a "Custom…" entry that falls
    /// through to the typed prompt.
    PortForwardPicker,
    /// Input values for a plugin command started without arguments.
    PluginForm,
}

impl Mode {
    /// Whether this mode is a transient overlay stacked on top of a host view,
    /// so entering it keeps the underlying view's session state alive (e.g.
    /// active PVC Explorer helper pod, open document source, RBAC request,
    /// running plugin, or skin preview).
    pub const fn is_overlay(self) -> bool {
        match self {
            Self::Command
            | Self::Help
            | Self::Filter
            | Self::DocFilter
            | Self::LogFilter
            | Self::Confirm
            | Self::Prompt
            | Self::PluginForm
            | Self::SortPicker
            | Self::CopyPicker => true,
            Self::Table
            | Self::Detail
            | Self::Logs
            | Self::Diff
            | Self::Events
            | Self::Namespaces
            | Self::Contexts
            | Self::Containers
            | Self::SetImage
            | Self::Drain
            | Self::Pulse
            | Self::Xray
            | Self::Rbac
            | Self::Explain
            | Self::Timeline
            | Self::Gitops
            | Self::Argocd
            | Self::Adjacent
            | Self::FluxMenu
            | Self::TransferMenu
            | Self::PortForwards
            | Self::Skins
            | Self::Snapshots
            | Self::Fleet
            | Self::Find
            | Self::PvcExplore
            | Self::Dir
            | Self::PortForwardPicker => false,
        }
    }
}

/// A request for the run loop to suspend the TUI and run an interactive
/// command (exec, edit, port-forward), then resume.
pub enum Suspend {
    Shell(Vec<String>),
    Recovery {
        argv: Vec<String>,
        failure: Box<CommandFailure>,
    },
    /// Run this context's exec auth plugin on the terminal, then retry
    /// through [`App::authenticated`].
    Authenticate {
        context: String,
        switch: bool,
    },
    /// Release the terminal and stop the process with `SIGTSTP`, so the
    /// shell's job control can resume it. The TUI returns on `fg`.
    Stop,
}

/// A native background port-forward started with `f`/`F` or `[[forwards]]`.
/// Cancelled on drop so a quit (or panic-unwind) never leaves a local TCP
/// listener or WebSocket tunnel open.
pub struct PortForward {
    pub(super) context: String,
    pub(super) cluster_url: String,
    pub(super) ns: String,
    pub(super) target: String,
    pub(super) ports: String,
    /// The `[[forwards]]` entry this instance was started from, if any —
    /// links a running forward back to its saved config in `:pf`.
    pub(super) config_name: Option<String>,
    pub(super) handle: crate::k8s::portforward::PortForwardHandle,
    /// Last state observed by the UI loop, used to flash state transitions once.
    pub(super) last_state: crate::k8s::portforward::ForwardState,
}

impl PortForward {
    pub fn label(&self) -> String {
        format!("{} {} -n {}", self.target, self.ports, self.ns)
    }

    pub fn state(&self) -> crate::k8s::portforward::ForwardState {
        self.handle.state()
    }

    pub fn local_port(&self) -> u16 {
        self.handle.local_port()
    }

    pub fn stop(&mut self) {
        self.handle.stop();
    }
}

/// Parameters passed to the port-forward spawner.
pub(super) struct PortForwardRequest {
    pub client: tokio::sync::watch::Receiver<kube::Client>,
    pub namespace: String,
    pub target: String,
    pub ports: String,
    pub on_state_change: Option<crate::k8s::portforward::StateNotify>,
}

/// Starts a background native port-forward. Overridable in tests so unit tests
/// run deterministically without binding real sockets or contacting a cluster.
type PortForwardSpawner = std::sync::Arc<
    dyn Fn(PortForwardRequest) -> std::io::Result<crate::k8s::portforward::PortForwardHandle>
        + Send
        + Sync,
>;

/// Test-binds one local address before a port-forward starts. Overridable in
/// tests: a port a test releases stays bound while a concurrently spawned
/// child still holds its inherited copy of the socket.
type PortBinder =
    std::sync::Arc<dyn Fn(std::net::IpAddr, u16) -> std::io::Result<()> + Send + Sync>;

/// Looks up the latest release (`force` skips the daily cache). Overridable
/// in tests so the unit suite never reaches GitHub.
type UpdateFetcher = fn(
    bool,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<crate::update::Release, String>> + Send>,
>;

/// Runs one `helm` command. Tests can replace it to avoid running Helm.
type HelmRunner = std::sync::Arc<
    dyn Fn(
            Vec<String>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// Connects to a remote kubeconfig context for cross-context `:diff`.
#[cfg(test)]
type CrossDiffConnector = std::sync::Arc<
    dyn Fn(
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<Cluster>> + Send>>
        + Send
        + Sync,
>;

fn default_update_fetcher(
    force: bool,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<crate::update::Release, String>> + Send>,
> {
    Box::pin(crate::update::check(force))
}

fn default_port_binder(address: std::net::IpAddr, port: u16) -> std::io::Result<()> {
    std::net::TcpListener::bind((address, port)).map(drop)
}

fn default_pf_spawner(
    req: PortForwardRequest,
) -> std::io::Result<crate::k8s::portforward::PortForwardHandle> {
    let target = crate::k8s::portforward::ForwardTarget::parse(&req.target)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let ports = crate::k8s::portforward::PortSpec::parse(&req.ports)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let backend = std::sync::Arc::new(crate::k8s::portforward::KubeBackend::from_watch(req.client));
    crate::k8s::portforward::start(
        backend,
        req.namespace,
        target,
        ports,
        crate::k8s::portforward::BindMode::Loopback,
        crate::k8s::portforward::ForwardTiming::default(),
        req.on_state_change,
    )
}

/// How dependents are handled on delete (kubectl `--cascade`, k9s propagation
/// picker). Cycled with `c` in the delete confirm dialog.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cascade {
    Background,
    Foreground,
    Orphan,
}

impl Cascade {
    fn next(self) -> Self {
        match self {
            Cascade::Background => Cascade::Foreground,
            Cascade::Foreground => Cascade::Orphan,
            Cascade::Orphan => Cascade::Background,
        }
    }

    fn policy(self) -> PropagationPolicy {
        match self {
            Cascade::Background => PropagationPolicy::Background,
            Cascade::Foreground => PropagationPolicy::Foreground,
            Cascade::Orphan => PropagationPolicy::Orphan,
        }
    }
}

enum ConfirmAction {
    /// One or more `(name, ns)` targets to delete (bulk when marked).
    Delete {
        kind: Kind,
        targets: Vec<(String, String)>,
        force: bool,
        cascade: Cascade,
        /// A "managed — will be recreated" warning when any target is owned by
        /// Flux or a controller (shown in the dialog).
        managed: Option<String>,
    },
    /// Approve or deny these CSRs through the `approval` subresource.
    CsrDecision {
        kind: Kind,
        approve: bool,
        objs: Vec<DynamicObject>,
    },
    /// Replace a resource via Kubernetes API after native YAML editing.
    YamlEdit {
        kind: Kind,
        name: String,
        ns: String,
        object: Box<DynamicObject>,
        from_document: bool,
    },
    /// Patch the keys changed in the decoded Secret editor.
    SecretEdit {
        kind: Kind,
        name: String,
        ns: String,
        patch: Value,
    },
    /// Pause or resume Deployment rollouts (`spec.paused`).
    RolloutPause {
        kind: Kind,
        targets: Vec<(String, String)>,
        paused: bool,
    },
    /// Apply taint/untaint operations to one or more nodes.
    Taint {
        kind: Kind,
        targets: Vec<String>,
        ops: Vec<mutations::TaintOp>,
    },
    /// Patch `metadata.labels` or `metadata.annotations` on one or more objects.
    MetadataPatch {
        kind: Kind,
        targets: Vec<(String, String)>,
        field: mutations::MetadataField,
        ops: Vec<mutations::MetadataOp>,
    },
    /// Shell into a pod, once a guardrail confirmation is satisfied.
    Exec {
        ns: String,
        name: String,
        container: Option<String>,
    },
    /// Attach to a pod container (`kubectl attach`), once a guardrail
    /// confirmation is satisfied.
    Attach {
        ns: String,
        name: String,
        container: Option<String>,
    },
    /// Copy a file between a pod and the local filesystem (`kubectl cp`),
    /// once its confirmation is satisfied. An upload is confirmed because a
    /// guardrail asked; a download because it would overwrite a local file.
    /// The direction has to travel with the action — running a download as an
    /// upload would write into the cluster, past every check the upload path
    /// makes.
    Transfer {
        ns: String,
        pod: String,
        container: Option<String>,
        upload: bool,
        src: String,
        dest: String,
    },
    /// One or more node names to cordon and drain.
    Drain {
        targets: Vec<String>,
        options: drain::DrainOptions,
    },
    /// Restart the marked workloads, or the current workload if none are marked.
    Restart {
        kind: Kind,
        targets: Vec<(String, String)>,
    },
    /// Roll a Helm release back to an earlier revision (`helm rollback`) —
    /// always a single revision, never bulk (mirrors k9s: rollback acts on
    /// the one selected history row).
    HelmRollback {
        ns: String,
        name: String,
        revision: String,
    },
    /// Roll a workload back to one of its revisions (`kubectl rollout undo
    /// --to-revision`), from the selected rollout history row.
    RolloutUndo {
        kind: Kind,
        workload: crate::rollout::Workload,
        name: String,
        uid: Option<String>,
        revision: i64,
        rev: Box<DynamicObject>,
    },
    /// Sync one or more ArgoCD Applications with pruning, which deletes
    /// resources no longer in Git.
    ArgocdSyncPrune {
        kind: Kind,
        targets: Vec<(String, String)>,
        from_argocd: bool,
        resources: Vec<crate::argocd::ResourceRef>,
    },
    /// Uninstall one or more Helm releases (`helm uninstall`), `(name, ns)`
    /// per release — bulk when marked, like [`ConfirmAction::Delete`].
    HelmUninstall { targets: Vec<(String, String)> },
    /// `kubectl apply` or `delete` a rendered manifest snapshot (`:dir`).
    Manifest {
        verb: dir::DirVerb,
        plan: dir::DirPlan,
    },
    /// Launch a privileged node debug pod (`kubectl debug node/<node>`) after
    /// previewing the host access it grants.
    NodeDebug {
        node: String,
        image: String,
        namespace: String,
        profile: Option<String>,
    },
    /// Delete the node debugger pods sofka launched this session (`:debug-clean`).
    CleanupDebuggers,
    Debug {
        ns: String,
        pod: String,
        target: Option<String>,
        image: String,
        recovery: Option<Box<CommandFailure>>,
    },
    /// Create a temporary pod that mounts a PVC nothing else mounts, so it can
    /// be browsed or shelled into.
    PvcHelper {
        ns: String,
        claim: String,
        intent: PvcIntent,
    },
    /// Shell into the pod a PVC is reachable through, once the `shell`
    /// guardrail is satisfied.
    PvcShell {
        ns: String,
        pod: String,
        container: String,
        path: String,
        claim: String,
    },
    /// Delete the PVC-explore helper pods left behind by earlier sessions.
    /// `None` sweeps every namespace, matching an all-namespaces view.
    PvcClean { scope: Option<String> },
    /// Suspend the TUI and run `context`'s exec auth plugin on the terminal,
    /// because it wants input such as an MFA code. `switch` when a context
    /// switch asked, which is retried afterwards; otherwise a watch did.
    Authenticate { context: String, switch: bool },
    /// Run a confirmed plugin (`confirm`/`dangerous`) once accepted — one job
    /// (label, argv) per target, so a bulk run confirms once.
    Plugin {
        jobs: Vec<crate::plugins::Job>,
        name: String,
        mode: PluginMode,
        timeout: u64,
        mutating: bool,
    },
}

impl ConfirmAction {
    fn is_mutating(&self) -> bool {
        match self {
            ConfirmAction::Authenticate { .. } => false,
            ConfirmAction::Transfer { upload, .. } => *upload,
            ConfirmAction::Plugin { mutating, .. } => *mutating,
            _ => true,
        }
    }
}

/// The workspace being cycled: its views and where in them we are.
pub struct ActiveWorkspace {
    pub name: String,
    pub views: Vec<crate::config::WorkspaceView>,
    pub index: usize,
}

/// How a plugin's output is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginMode {
    /// Interactive, inheriting the terminal (default) — suspends the TUI.
    Terminal,
    /// Captured off-thread into a scrollable document view.
    Popup,
    /// Versioned JSON report rendered as a searchable document.
    Report,
    /// Detached; a notification flashes on completion.
    Background,
}

#[derive(Clone, Debug)]
struct PodLogTarget {
    ns: String,
    name: String,
    uid: Option<String>,
    containers: Vec<String>,
}

/// The current log source, retained for stream restarts.
#[derive(Clone, Debug)]
enum LogSource {
    /// The marked pods captured when the log view opens.
    Pods(Vec<PodLogTarget>),
    /// One pod: only its annotated default container until `a` switches to
    /// every container; every container when the pod has no annotation.
    Pod {
        ns: String,
        name: String,
        uid: Option<String>,
        containers: Vec<String>,
        default: Option<String>,
        all_containers: bool,
    },
    /// All pods matching a label selector (aggregated workload logs).
    Selector { ns: String, labels: String },
    /// A single container (container picker / previous logs).
    Single {
        ns: String,
        pod: String,
        container: Option<String>,
        previous: bool,
    },
    /// The configured external log provider (`[providers.logs]`), queried for
    /// the selection instead of the kubelet — survives pod restarts and covers
    /// deleted pods and whole namespaces.
    Provider {
        request: crate::providers::LogRequest,
    },
}

enum PromptKind {
    Scale {
        targets: Vec<(String, String)>,
    },
    PortForwardRemote {
        ns: String,
        name: String,
    },
    PortForwardLocal {
        ns: String,
        target: String,
        remote: String,
    },
    SetImage {
        ns: String,
        name: String,
        plural: String,
        container: String,
    },
    ChartVersion {
        ns: String,
        name: String,
    },
    /// Debug image for an ephemeral debug container (`:debug`), prefilled with
    /// the configured default. `target` pins `--target=<container>` when the
    /// workflow was launched from the container picker.
    Debug {
        ns: String,
        pod: String,
        target: Option<String>,
        recovery: Option<Box<CommandFailure>>,
    },
    /// File-transfer path prompts (`t` on a pod), asked in two steps: the
    /// source path first (`src` is `None`), then the destination with the
    /// answered source carried along. `container` pins `-c` when launched
    /// from the container picker.
    Transfer {
        ns: String,
        pod: String,
        container: Option<String>,
        upload: bool,
        src: Option<String>,
    },
    /// New lookback period for the logs view (`T`), the only
    /// prompt opened from (and returning to) [`Mode::Logs`].
    LogLookback,
    /// A guardrail typed-confirmation: the action runs only if the input
    /// matches `expected` (a resource or context name).
    GuardConfirm {
        expected: String,
        action: Box<ConfirmAction>,
    },
    /// New name for a kubeconfig context (`r` in the context switcher) —
    /// opened from (and returning to) [`Mode::Contexts`].
    RenameContext {
        old: String,
    },
    /// Taint/untaint expression(s) for marked or selected nodes.
    Taint {
        kind: Kind,
        targets: Vec<String>,
        managed: Option<String>,
    },
    /// Bulk label or annotation `key=value` / `key-` pairs.
    MetadataPatch {
        kind: Kind,
        targets: Vec<(String, String)>,
        field: mutations::MetadataField,
        managed: Option<String>,
    },
}

impl PromptKind {
    fn is_context_scoped(&self) -> bool {
        !matches!(self, PromptKind::RenameContext { .. })
    }

    fn is_mutating(&self) -> bool {
        matches!(
            self,
            PromptKind::Scale { .. }
                | PromptKind::SetImage { .. }
                | PromptKind::ChartVersion { .. }
                | PromptKind::Debug { .. }
                | PromptKind::Transfer { upload: true, .. }
                | PromptKind::Taint { .. }
                | PromptKind::MetadataPatch { .. }
        )
    }
}

/// What the last draw of a findings view (explain, GitOps, Argo CD) measured,
/// and how far the selected finding is scrolled. A wrapped finding can be
/// taller than the list, and the list only scrolls between findings, so `j`/`k`
/// walk through such a finding's rows before moving on.
#[derive(Default)]
pub struct FindingsScroll {
    /// Display rows of each finding, in list order.
    pub heights: Vec<usize>,
    /// Rows inside the list's border.
    pub visible: usize,
    /// The finding `skip` applies to, by position and text: another
    /// selection, or a refreshed report with different text at the same
    /// position, shows from its top.
    pub item: Option<(usize, String)>,
    /// Leading rows of `item` scrolled past.
    pub skip: usize,
}

impl FindingsScroll {
    /// Rows of the selected finding scrolled past, clamped to what the
    /// current layout allows.
    pub fn skip_for(&self, selected: Option<usize>, findings: &[crate::explain::Finding]) -> usize {
        match (selected, &self.item) {
            (Some(i), Some((item, text)))
                if *item == i && findings.get(i).is_some_and(|f| f.text == *text) =>
            {
                self.skip.min(self.max_skip(i))
            }
            _ => 0,
        }
    }

    /// Point the scroll at row `skip` of finding `i`.
    fn set(&mut self, i: usize, findings: &[crate::explain::Finding], skip: usize) {
        self.item = findings.get(i).map(|f| (i, f.text.clone()));
        self.skip = skip;
    }

    fn max_skip(&self, i: usize) -> usize {
        self.heights
            .get(i)
            .copied()
            .unwrap_or(1)
            .saturating_sub(self.visible.max(1))
    }
}

#[derive(Default)]
pub struct Scrollable {
    pub title: String,
    /// Mask sensitive header and status values while this document is visible.
    pub redact_header: bool,
    /// The document is YAML, so `ctrl-s` saves it as `.yaml`.
    pub yaml: bool,
    pub lines: VecDeque<String>,
    /// Vertical scroll offset in rendered display rows. `usize` on purpose: a
    /// paused wrapped log buffer can far exceed `u16`.
    pub scroll: usize,
    /// Cached document layout from the last draw. Logs keep their equivalent
    /// viewport and wrapping index in [`LogsView`] instead.
    viewport: Option<DocumentViewport>,
    /// Horizontal scroll offset in columns, for views (`describe`, events) whose
    /// lines run past the right edge. Ignored while `wrap` is on.
    pub hscroll: usize,
    /// Line-wrap toggle. When on, long lines fold instead of being clipped, and
    /// horizontal scrolling is disabled.
    pub wrap: bool,
    /// Case-insensitive substring search (`/`), vim-style: the full document
    /// stays rendered with every match highlighted, and `n`/`N` step between
    /// them. Reset whenever a fresh document replaces the view. (The help view
    /// keeps its own filtering search in `help_filter`.)
    pub filter: String,
    /// Which match `n`/`N` last landed on (0-based into [`Self::match_lines`]),
    /// for the `[cur/total]` counter and relative stepping.
    pub match_idx: usize,
    /// Bumped whenever [`Self::lines`] is replaced in place, so the match
    /// cache below can tell "same document" from "same line count".
    revision: u64,
    /// Memoized [`Self::match_lines`], valid for one `(filter, revision,
    /// line count)`.
    ///
    /// `doc_title` calls `match_lines` on every frame just to render the
    /// `[2/5]` counter, and the old implementation lowercased *every line of
    /// the document* into a fresh `String` each time. On a large describe or
    /// YAML view with a `/` search active that was thousands of allocations
    /// at up to 62 Hz.
    match_cache: RefCell<Option<MatchCache>>,
    /// `V` line selection over source line indices.
    selection: Option<LineSelection>,
    /// The selection cursor moved; the next draw scrolls it into view.
    reveal_cursor: bool,
}

struct MatchCache {
    filter: String,
    revision: u64,
    line_count: usize,
    matches: Vec<usize>,
}

struct DocumentViewport {
    widest: usize,
    width: usize,
    height: usize,
    wrap: bool,
    revision: u64,
    line_count: usize,
    /// Cumulative display-row end for every source line.
    ends: Vec<usize>,
}

impl DocumentViewport {
    fn total_rows(&self) -> usize {
        self.ends.last().copied().unwrap_or(0)
    }

    fn line_at_row(&self, row: usize) -> usize {
        self.ends.partition_point(|&end| end <= row)
    }

    fn line_start(&self, line: usize) -> usize {
        line.checked_sub(1)
            .and_then(|i| self.ends.get(i).copied())
            .unwrap_or(0)
    }
}

/// One command-palette suggestion — a built-in command (`:ctx`, `:pulse`), a
/// resource kind from the catalog, or an argument completion (a namespace after
/// `:<kind>`, a context after `:ctx`). Fuzzy-matched together.
#[derive(Clone)]
pub struct Suggestion {
    pub label: String,
    pub kind: SuggestKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SuggestKind {
    Command,
    Resource,
    /// Namespace argument for `:<kind> <ns>` — Enter switches kind + namespace.
    Namespace,
    /// Context argument for `:ctx <name>` — Enter switches context.
    Context,
    /// A saved bookmark — Enter applies its full navigation command.
    Bookmark,
    /// A saved workspace — Enter opens it (lands on its first view).
    Workspace,
    /// A named layout for `:layout <name>` or `:<kind> -o <name>`.
    Layout,
    /// A word after `:config`: `edit`, then the level.
    ConfigArg,
    /// A subargument after `:preview`: mode, layout, or on/off.
    PreviewArg,
}

/// A built-in palette action, plus the names/aliases that select it. The first
/// name is the canonical label shown in the suggestion list; every name is
/// fuzzy-matched and accepted on Enter. Single source of truth for both the
/// suggestions and dispatch.
struct PaletteCommand {
    action: PaletteAction,
    names: &'static [&'static str],
}

#[derive(Clone, Copy)]
enum PaletteAction {
    Quit,
    Mouse,
    Ctx,
    Pulse,
    Xray,
    Users,
    Groups,
    Policy,
    Explain,
    Timeline,
    Gitops,
    Argocd,
    Adjacent,
    CanI,
    Journal,
    Debug,
    DebugClean,
    Bundle,
    BundleSave,
    Snapshot,
    Snapshots,
    Info,
    CheckUpdate,
    Fleet,
    Rightsize,
    PvcExplore,
    PvcClean,
    Dir,
    Find,
    Diff,
    RolloutHistory,
    RolloutPause,
    RolloutResume,
    Taint,
    Label,
    Annotate,
    Events,
    PortForwards,
    ProviderLogs,
    Skin,
    Helm,
    Workloads,
    NsResources,
    ApiResources,
    Notify,
    Reload,
    Layout,
    ConfigInfo,
    PluginActivity,
    Preview,
}

impl PaletteAction {
    /// Commands that act on the selected row, and so in the workloads view
    /// run with that row's kind.
    fn acts_on_row(self) -> bool {
        matches!(
            self,
            PaletteAction::Xray
                | PaletteAction::Explain
                | PaletteAction::Timeline
                | PaletteAction::Gitops
                | PaletteAction::Argocd
                | PaletteAction::Adjacent
                | PaletteAction::Debug
                | PaletteAction::Bundle
                | PaletteAction::BundleSave
                | PaletteAction::Rightsize
                | PaletteAction::Diff
                | PaletteAction::RolloutHistory
                | PaletteAction::RolloutPause
                | PaletteAction::RolloutResume
                | PaletteAction::Taint
                | PaletteAction::Label
                | PaletteAction::Annotate
                | PaletteAction::Notify
                | PaletteAction::ProviderLogs
        )
    }
}

const PALETTE_COMMANDS: &[PaletteCommand] = &[
    PaletteCommand {
        action: PaletteAction::Mouse,
        names: &["mouse"],
    },
    PaletteCommand {
        action: PaletteAction::Preview,
        names: &["preview"],
    },
    PaletteCommand {
        action: PaletteAction::PluginActivity,
        names: &["plugin-activity"],
    },
    PaletteCommand {
        action: PaletteAction::Ctx,
        names: &["ctx", "context", "contexts"],
    },
    PaletteCommand {
        action: PaletteAction::Helm,
        names: &["helm", "hm"],
    },
    PaletteCommand {
        action: PaletteAction::Workloads,
        names: workloads::NAMES,
    },
    PaletteCommand {
        action: PaletteAction::NsResources,
        names: ns_resources::NAMES,
    },
    PaletteCommand {
        action: PaletteAction::ApiResources,
        names: api_resources::NAMES,
    },
    PaletteCommand {
        action: PaletteAction::Pulse,
        names: &["pulse", "dashboard", "pu"],
    },
    PaletteCommand {
        action: PaletteAction::Xray,
        names: &["xray", "x"],
    },
    PaletteCommand {
        action: PaletteAction::Explain,
        names: &["explain", "why", "diagnose"],
    },
    PaletteCommand {
        action: PaletteAction::Timeline,
        names: &["timeline", "tl", "history"],
    },
    PaletteCommand {
        action: PaletteAction::RolloutHistory,
        names: &["rollout-history"],
    },
    PaletteCommand {
        action: PaletteAction::RolloutPause,
        names: &["rollout-pause"],
    },
    PaletteCommand {
        action: PaletteAction::RolloutResume,
        names: &["rollout-resume"],
    },
    PaletteCommand {
        action: PaletteAction::Taint,
        names: &["taint"],
    },
    PaletteCommand {
        action: PaletteAction::Label,
        names: &["label"],
    },
    PaletteCommand {
        action: PaletteAction::Annotate,
        names: &["annotate"],
    },
    PaletteCommand {
        action: PaletteAction::Adjacent,
        names: &["adjacent", "adj", "related"],
    },
    PaletteCommand {
        action: PaletteAction::Gitops,
        names: &["gitops", "flux", "reconcile", "recon"],
    },
    PaletteCommand {
        action: PaletteAction::Argocd,
        names: &["argocd", "argo"],
    },
    PaletteCommand {
        action: PaletteAction::Users,
        names: &["users"],
    },
    PaletteCommand {
        action: PaletteAction::Groups,
        names: &["groups"],
    },
    PaletteCommand {
        action: PaletteAction::Policy,
        names: &["policy"],
    },
    PaletteCommand {
        action: PaletteAction::CanI,
        names: &["can-i", "cani", "can"],
    },
    PaletteCommand {
        action: PaletteAction::Journal,
        names: &["journal", "audit", "actions"],
    },
    PaletteCommand {
        action: PaletteAction::Debug,
        names: &["debug", "ephemeral", "dbg"],
    },
    PaletteCommand {
        action: PaletteAction::DebugClean,
        names: &["debug-clean", "debug-cleanup", "dbgclean"],
    },
    PaletteCommand {
        action: PaletteAction::Bundle,
        names: &["bundle", "diag", "incident"],
    },
    PaletteCommand {
        action: PaletteAction::BundleSave,
        names: &["bundle-save", "bundle-write"],
    },
    PaletteCommand {
        action: PaletteAction::Snapshot,
        names: &["snapshot", "snap", "dump"],
    },
    PaletteCommand {
        action: PaletteAction::Snapshots,
        names: &["snapshots", "dumps"],
    },
    PaletteCommand {
        action: PaletteAction::Notify,
        names: &["notify", "bell"],
    },
    PaletteCommand {
        action: PaletteAction::Dir,
        names: &["dir"],
    },
    PaletteCommand {
        action: PaletteAction::Find,
        names: &["find", "fd"],
    },
    PaletteCommand {
        action: PaletteAction::Diff,
        names: &["diff"],
    },
    PaletteCommand {
        action: PaletteAction::Events,
        names: &["events", "event"],
    },
    PaletteCommand {
        action: PaletteAction::PortForwards,
        names: &["pf", "portforwards", "forwards"],
    },
    PaletteCommand {
        action: PaletteAction::ProviderLogs,
        names: &["vlogs", "loki", "plogs", "providerlogs"],
    },
    PaletteCommand {
        action: PaletteAction::Skin,
        names: &["skin", "skins"],
    },
    PaletteCommand {
        action: PaletteAction::Reload,
        names: &["reload"],
    },
    PaletteCommand {
        action: PaletteAction::Layout,
        names: &["layout"],
    },
    PaletteCommand {
        action: PaletteAction::ConfigInfo,
        names: &["config", "cfg"],
    },
    PaletteCommand {
        action: PaletteAction::Info,
        names: &["info", "diagnostics", "about"],
    },
    PaletteCommand {
        action: PaletteAction::CheckUpdate,
        names: &["check-update", "update-check"],
    },
    PaletteCommand {
        action: PaletteAction::Fleet,
        names: &["fleet", "clusters", "multi"],
    },
    PaletteCommand {
        action: PaletteAction::Rightsize,
        names: &["rightsize", "sizing", "vpa"],
    },
    PaletteCommand {
        action: PaletteAction::PvcExplore,
        // Both names stay prefixed. A bare "pvc" is the kubectl alias for
        // the PVC list, and a palette command outranks a kind, so claiming it
        // would stop `:pvc` navigating; bare "explore"/"browse" are words a
        // user plugin may already have taken, and the palette reserves what
        // it names.
        names: &["pvc-explore", "pvc-browse"],
    },
    PaletteCommand {
        action: PaletteAction::PvcClean,
        names: &["pvc-clean", "pvc-cleanup"],
    },
    PaletteCommand {
        action: PaletteAction::Quit,
        names: &["quit", "q", "q!"],
    },
];

impl Scrollable {
    fn empty() -> Self {
        Self::default()
    }
    pub fn scroll_by(&mut self, delta: i32) {
        let max = self.max_scroll() as i64;
        self.scroll = (self.scroll as i64 + delta as i64).clamp(0, max) as usize;
    }

    pub(crate) fn scroll_to_bottom(&mut self) {
        self.scroll = self.max_scroll();
    }

    pub(crate) fn set_viewport(&mut self, width: usize, height: usize) {
        let width = width.max(1);
        let anchor = self.viewport.as_ref().and_then(|viewport| {
            (viewport.width != width
                && viewport.wrap == self.wrap
                && viewport.revision == self.revision
                && viewport.line_count == self.lines.len())
            .then(|| {
                let line = viewport.line_at_row(self.scroll);
                (line, self.scroll.saturating_sub(viewport.line_start(line)))
            })
        });
        let stale = self.viewport.as_ref().is_none_or(|viewport| {
            viewport.width != width
                || viewport.wrap != self.wrap
                || viewport.revision != self.revision
                || viewport.line_count != self.lines.len()
        });
        if stale {
            let mut widest = 0usize;
            let mut rows = 0usize;
            let ends = self
                .lines
                .iter()
                .map(|line| {
                    widest = widest.max(line.as_str().width());
                    let line_rows = if self.wrap {
                        crate::ui::wrapped_height(line, width)
                    } else {
                        1
                    };
                    rows = rows.saturating_add(line_rows);
                    rows
                })
                .collect();
            self.viewport = Some(DocumentViewport {
                widest,
                width,
                height,
                wrap: self.wrap,
                revision: self.revision,
                line_count: self.lines.len(),
                ends,
            });
        } else if let Some(viewport) = self.viewport.as_mut() {
            viewport.height = height;
        }
        if let Some((line, offset)) = anchor
            && let Some(viewport) = &self.viewport
            && let Some(&end) = viewport.ends.get(line)
        {
            let start = viewport.line_start(line);
            self.scroll = start + offset.min(end.saturating_sub(start + 1));
        }
        self.scroll = self.scroll.min(self.max_scroll());
    }

    pub(crate) fn visible_source_window(&self) -> (usize, usize, usize) {
        let Some(viewport) = self.viewport.as_ref() else {
            let start = self.scroll.min(self.lines.len());
            return (start, self.lines.len(), 0);
        };
        if viewport.height == 0 {
            return (0, 0, 0);
        }

        let start = viewport.line_at_row(self.scroll).min(self.lines.len());
        let row_offset = self.scroll.saturating_sub(viewport.line_start(start));
        let visible_end = self.scroll.saturating_add(viewport.height);
        let end = viewport
            .ends
            .partition_point(|&line_end| line_end < visible_end)
            .saturating_add(1)
            .min(self.lines.len());
        (start, end, row_offset)
    }

    pub(crate) fn scroll_dimensions(&self) -> (usize, usize) {
        self.viewport
            .as_ref()
            .map_or((self.lines.len(), 0), |v| (v.total_rows(), v.widest))
    }

    fn max_scroll(&self) -> usize {
        self.viewport.as_ref().map_or_else(
            || self.lines.len().saturating_sub(1),
            |viewport| viewport.total_rows().saturating_sub(viewport.height),
        )
    }

    fn scroll_to_line(&mut self, line: usize) {
        let row = self
            .viewport
            .as_ref()
            .map_or(line, |viewport| viewport.line_start(line));
        self.scroll = row.min(self.max_scroll());
    }

    fn source_line_at_scroll(&self) -> usize {
        self.viewport
            .as_ref()
            .map_or(self.scroll, |viewport| viewport.line_at_row(self.scroll))
    }

    /// Scroll horizontally by `delta` columns, clamped to the widest line. A
    /// no-op while wrapping, since wrapped lines have no off-screen right edge.
    pub fn scroll_h(&mut self, delta: i32) {
        if self.wrap {
            return;
        }
        let widest = self
            .lines
            .iter()
            .map(|line| line.as_str().width())
            .max()
            .unwrap_or(0);
        let max = widest.saturating_sub(1) as i64;
        self.hscroll = (self.hscroll as i64 + delta as i64).clamp(0, max) as usize;
    }
    /// Toggle line wrap. Turning it on resets the horizontal offset so the view
    /// snaps back to the left margin. Returns the new state.
    pub fn toggle_wrap(&mut self) -> bool {
        let current_line = self.source_line_at_scroll();
        let dimensions = self
            .viewport
            .as_ref()
            .map(|viewport| (viewport.width, viewport.height));
        self.wrap = !self.wrap;
        if self.wrap {
            self.hscroll = 0;
        }
        self.viewport = None;
        if let Some((width, height)) = dimensions {
            self.set_viewport(width, height);
            self.scroll_to_line(current_line);
        }
        self.wrap
    }

    /// A fresh document view. The binary uses this because `Scrollable` has
    /// private cache fields it can't name from outside the library.
    pub fn doc(title: String, lines: Vec<String>) -> Self {
        Scrollable {
            title,
            lines: lines.into(),
            ..Default::default()
        }
    }

    /// Bumped whenever the existing lines are disturbed (replaced, trimmed
    /// from the front, cleared) — anything that shifts or invalidates
    /// previously-computed line indices. A pure append does *not* bump it, so
    /// derived indices can be extended instead of rebuilt.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Drop `n` lines from the front (log-buffer trimming). Shifts every
    /// index, so it bumps the revision.
    pub fn drain_front(&mut self, n: usize) {
        self.lines.drain(0..n);
        self.revision = self.revision.wrapping_add(1);
        self.viewport = None;
    }

    /// Drop every line.
    pub fn clear_lines(&mut self) {
        self.lines.clear();
        self.revision = self.revision.wrapping_add(1);
        self.viewport = None;
    }

    /// Replace the document, invalidating the search-match cache.
    ///
    /// Every other site builds a whole new `Scrollable` (which starts with an
    /// empty cache); this is the one path that swaps the lines underneath a
    /// live view — a refreshed events list — where the new document can have
    /// the same line count as the old one.
    pub fn replace_lines(&mut self, lines: VecDeque<String>) {
        let dimensions = self
            .viewport
            .as_ref()
            .map(|viewport| (viewport.width, viewport.height));
        self.lines = lines;
        self.scroll_h(0);
        self.clamp_selection();
        self.revision = self.revision.wrapping_add(1);
        self.viewport = None;
        if let Some((width, height)) = dimensions {
            self.set_viewport(width, height);
        } else {
            self.scroll = self.scroll.min(self.max_scroll());
        }
    }

    /// Line indices (0-based) containing the active search query, matched
    /// case-insensitively as a substring. Empty when no search is active.
    ///
    /// Memoized: this is called once per frame from `doc_title` and again per
    /// keypress from `n`/`N`, always over the whole document.
    pub fn match_lines(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return Vec::new();
        }
        let line_count = self.lines.len();
        if let Some(c) = self.match_cache.borrow().as_ref()
            && c.revision == self.revision
            && c.line_count == line_count
            && c.filter == self.filter
        {
            return c.matches.clone();
        }

        // Plain case-insensitive substring — deliberately *not* `LogMatcher`,
        // which would give `!` and `/re/` special meaning that the document
        // search has never had. Same SIMD-backed automaton underneath, without
        // lowercasing every line into a throwaway `String`.
        let matcher = crate::logfilter::Substring::new(&self.filter);
        let matches: Vec<usize> = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| matcher.matches(l))
            .map(|(i, _)| i)
            .collect();

        *self.match_cache.borrow_mut() = Some(MatchCache {
            filter: self.filter.clone(),
            revision: self.revision,
            line_count,
            matches: matches.clone(),
        });
        matches
    }

    /// Finalize a search: scroll to the first match at or after the current
    /// position (wrapping to the first if none follow), so `⏎` lands on a hit
    /// without disturbing the rest of the document. No-op with no matches.
    pub fn focus_first_match(&mut self) {
        let matches = self.match_lines();
        if matches.is_empty() {
            return;
        }
        let current_line = self.source_line_at_scroll();
        let pos = matches.iter().position(|&i| i >= current_line).unwrap_or(0);
        self.match_idx = pos;
        self.scroll_to_line(matches[pos]);
    }

    /// Step to the next (`forward`) or previous match, wrapping around, and
    /// scroll it into view. No-op with no matches.
    pub fn step_match(&mut self, forward: bool) {
        let matches = self.match_lines();
        let n = matches.len();
        if n == 0 {
            return;
        }
        let cur = self.match_idx.min(n - 1);
        self.match_idx = if forward {
            (cur + 1) % n
        } else {
            (cur + n - 1) % n
        };
        self.scroll_to_line(matches[self.match_idx]);
    }
}

/// Which buffer lines pass the filter, and where each lands in display rows.
///
/// `draw_logs` used to rebuild both of these from scratch on every frame: a
/// `Vec<&String>` of every matching line, plus — with wrap on — a
/// `wrapped_height` walk over every one of them. The buffer holds up to 5,000
/// lines while following and 100,000 while paused, and the viewport shows ~40,
/// so that was O(buffer) work at up to 62 Hz to render O(viewport).
///
/// This index is keyed on `(filter, wrap width, revision)` and, crucially,
/// *extends* when lines are appended rather than rebuilding — a following log
/// stream grows the buffer every batch, so a rebuild-on-length-change cache
/// would never hit.
#[derive(Default)]
pub struct LogIndex {
    filter: String,
    /// Wrap width in columns, or 0 when wrapping is off.
    wrap_width: usize,
    revision: u64,
    /// How many buffer lines have been folded in so far.
    consumed: usize,
    /// Buffer indices in display order. None is a visual marker row.
    shown: Vec<Option<u32>>,
    /// Where each log line sits in [`Self::shown`], markers left out, so a
    /// line selection finds lines by binary search.
    lines: Vec<u32>,
    consumed_markers: usize,
    /// Cumulative display rows *through* `shown[i]`, so the first row of
    /// `shown[i]` is `ends[i-1]` (0 for i == 0).
    ends: Vec<u32>,
    total_rows: usize,
}

impl LogIndex {
    pub fn total_rows(&self) -> usize {
        self.total_rows
    }

    pub fn shown_len(&self) -> usize {
        self.shown.len()
    }

    pub fn matched_lines(&self) -> usize {
        self.shown.len() - self.consumed_markers
    }

    /// Source index of a displayed entry. Markers return None.
    pub fn line_at(&self, i: usize) -> Option<usize> {
        self.shown.get(i).copied().flatten().map(|x| x as usize)
    }

    /// Display row where the `i`th shown line starts.
    pub fn start_row(&self, i: usize) -> usize {
        match i.checked_sub(1) {
            None => 0,
            Some(prev) => self.ends.get(prev).copied().unwrap_or(0) as usize,
        }
    }

    /// Display rows occupied by the `i`th shown line.
    pub fn height_at(&self, i: usize) -> usize {
        self.ends.get(i).copied().unwrap_or(0) as usize - self.start_row(i)
    }

    /// Index of the first shown line that reaches display row `row` — a
    /// binary search over the cumulative row ends, replacing a linear walk
    /// from the top of the buffer.
    pub fn first_at_row(&self, row: usize) -> usize {
        self.ends.partition_point(|&end| (end as usize) <= row)
    }

    fn reset(&mut self, filter: &str, wrap_width: usize, revision: u64) {
        self.filter.clear();
        self.filter.push_str(filter);
        self.wrap_width = wrap_width;
        self.revision = revision;
        self.consumed = 0;
        self.consumed_markers = 0;
        self.shown.clear();
        self.lines.clear();
        self.ends.clear();
        self.total_rows = 0;
    }
}

/// All state for the streaming logs view, grouped so it doesn't sprawl across
/// the top-level `App` struct.
pub struct LogsView {
    pub view: Scrollable,
    /// Timestamp text and sort keys for the corresponding display lines.
    line_meta: VecDeque<logs::LogLineMeta>,
    /// Stable position of the first retained source line.
    line_offset: usize,
    /// Each marker precedes the source line at this stable position.
    markers: VecDeque<usize>,
    pub follow: bool,
    pub filter: String,
    /// Compiled form of [`Self::filter`] (substring / regex / inverse). Rebuilt
    /// by [`Self::set_filter`] whenever the filter text changes.
    pub matcher: crate::logfilter::LogMatcher,
    pub warnings_only: bool,
    pub wrap: bool,
    pub timestamps: bool,
    pub json: logs::JsonView,
    json_budget: usize,
    raw_bytes: usize,
    byte_cap: usize,
    record_time: logs::RecordTime,
    pub stopped: bool,
    /// Fullscreen (`F`, k9s): the pane takes the whole frame with no header,
    /// borders, or status line, so terminal text selection copies clean lines.
    /// Session-sticky like `wrap`/`timestamps`; seeded from `[logs] fullscreen`.
    pub fullscreen: bool,
    /// Lookback for the kubelet streams, set by `T` or the `0`–`5` keys:
    /// `Some(secs)` streams only logs newer than `secs`, `Some(0)` forces the
    /// plain tail, `None` follows the config (`[logs] since`/`tail`).
    pub since_anchor: Option<i64>,
    /// Total rendered rows (post-wrap, post-filter) and inner viewport height
    /// from the last draw. Recorded so key handlers clamp the scroll in the
    /// same *display-row* units the renderer uses — otherwise a wrapped buffer
    /// (rows ≫ lines) makes a pause-then-scroll jump to a stale offset.
    pub viewport_rows: usize,
    pub viewport_h: usize,
    /// Wrap width used at the last draw (0 = wrap off). Lets the message
    /// handler convert trimmed *lines* into the display *rows* they occupied
    /// when shifting a paused scroll anchor.
    pub last_wrap_width: usize,
    /// Furthest useful horizontal offset for the rows on screen at the last
    /// draw (0 while wrapping), so `←`/`→` clamp without scanning the buffer.
    pub max_hscroll: usize,
    /// The current source, retained for stream restarts.
    source: Option<LogSource>,
    /// Filter/wrap index over [`Self::view`], maintained incrementally.
    index: LogIndex,
    /// `V` line selection over stable line positions, like [`Self::markers`].
    selection: Option<LineSelection>,
    /// Autoscroll before the selection paused it, restored when it ends.
    selection_follow: bool,
    /// The selection cursor moved; the next draw scrolls it into view.
    reveal_cursor: bool,
}

impl Default for LogsView {
    fn default() -> Self {
        Self {
            view: Scrollable::empty(),
            line_meta: VecDeque::new(),
            line_offset: 0,
            markers: VecDeque::new(),
            follow: true,
            filter: String::new(),
            matcher: crate::logfilter::LogMatcher::default(),
            warnings_only: false,
            wrap: false,
            timestamps: false,
            json: logs::JsonView::Raw,
            json_budget: logs::JSON_CACHE_LIMIT,
            raw_bytes: 0,
            byte_cap: logs::MAX_LOG_BUFFER_BYTES,
            record_time: logs::RecordTime::default(),
            stopped: false,
            fullscreen: false,
            since_anchor: None,
            viewport_rows: 0,
            viewport_h: 0,
            last_wrap_width: 0,
            max_hscroll: 0,
            source: None,
            index: LogIndex::default(),
            selection: None,
            selection_follow: false,
            reveal_cursor: false,
        }
    }
}

impl LogsView {
    fn reset_index(&mut self) {
        self.index
            .reset(&self.filter, self.index.wrap_width, self.view.revision());
    }

    fn add_marker(&mut self, cap: usize) {
        self.markers
            .push_back(self.line_offset + self.view.lines.len());
        self.limit_markers(cap);
    }

    fn limit_markers(&mut self, cap: usize) {
        let overflow = self.markers.len().saturating_sub(cap.max(1));
        if overflow == 0 {
            return;
        }
        if !self.follow {
            self.refresh_index(self.last_wrap_width);
            let removed_before_scroll = self
                .index
                .shown
                .iter()
                .enumerate()
                .filter(|(_, line)| line.is_none())
                .take(overflow)
                .filter(|(i, _)| self.index.start_row(*i) < self.view.scroll)
                .count();
            self.view.scroll = self.view.scroll.saturating_sub(removed_before_scroll);
        }
        self.markers.drain(..overflow);
        self.reset_index();
    }

    fn clear_lines(&mut self) {
        self.end_selection();
        self.view.clear_lines();
        self.line_meta.clear();
        self.json_budget = logs::JSON_CACHE_LIMIT;
        self.raw_bytes = 0;
        self.markers.clear();
        self.line_offset = 0;
        self.viewport_rows = 0;
        self.reset_index();
    }

    fn drain_front(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let count = count.min(self.view.lines.len());
        self.line_offset += count;
        self.clamp_selection();
        let removed_markers = self.markers.partition_point(|&pos| pos < self.line_offset);
        if !self.follow {
            let rows: usize = self
                .view
                .lines
                .iter()
                .take(count)
                .enumerate()
                .filter(|(i, line)| self.matches(line, self.line_meta.get(*i)))
                .map(|(i, _)| logs::display_height(self.display_line(i), self.last_wrap_width))
                .sum();
            self.view.scroll = self.view.scroll.saturating_sub(rows + removed_markers);
        }
        let drained_bytes: usize = self.view.lines.iter().take(count).map(String::len).sum();
        self.raw_bytes = self.raw_bytes.saturating_sub(drained_bytes);
        self.markers.drain(..removed_markers);
        for meta in self.line_meta.drain(..count.min(self.line_meta.len())) {
            self.json_budget = (self.json_budget + meta.json_charge).min(logs::JSON_CACHE_LIMIT);
        }
        self.view.drain_front(count);
        self.reset_index();
    }

    /// Replace the filter text and recompile its matcher (substring / regex /
    /// inverse) in one place, so the cached matcher never drifts.
    pub fn set_filter(&mut self, filter: String) {
        self.matcher = crate::logfilter::LogMatcher::new(&filter);
        self.filter = filter;
    }

    pub fn toggle_warnings(&mut self) {
        self.warnings_only = !self.warnings_only;
        self.view.scroll = 0;
        self.reset_index();
    }

    fn is_warning_or_error_line(
        json: logs::JsonView,
        line: &str,
        meta: Option<&logs::LogLineMeta>,
    ) -> bool {
        let sev = if json == logs::JsonView::Record
            && let Some(meta) = meta
            && let Some(sev) = meta.record_level_severity()
        {
            sev
        } else {
            crate::logfilter::severity(line)
        };
        matches!(
            sev,
            crate::logfilter::Severity::Warning | crate::logfilter::Severity::Error
        )
    }

    /// Whether the line passes both active filters.
    fn matches(&self, line: &str, meta: Option<&logs::LogLineMeta>) -> bool {
        self.matcher
            .matches_shown(line, meta.and_then(|meta| meta.display(self.json)))
            && (!self.warnings_only || Self::is_warning_or_error_line(self.json, line, meta))
    }

    /// The index as it stands. Call [`Self::refresh_index`] first — this does
    /// not update it. Split from the refresh so the renderer can hold the
    /// index and the line buffer at the same time.
    pub fn index(&self) -> &LogIndex {
        &self.index
    }

    /// Bring the filter/wrap index up to date with the buffer.
    ///
    /// Rebuilds only when the filter, wrap width, or buffer revision changed;
    /// otherwise folds in just the lines appended since the last call. Pass
    /// `wrap_width = 0` when wrapping is off.
    pub fn refresh_index(&mut self, wrap_width: usize) -> &LogIndex {
        // Field-level destructuring: the loop needs `&mut index` while reading
        // `view` and `matcher`, which a plain `&mut self` borrow would forbid.
        let LogsView {
            view,
            filter,
            matcher,
            warnings_only,
            index,
            markers,
            line_offset,
            json,
            line_meta,
            ..
        } = self;

        let revision = view.revision();
        let len = view.lines.len();
        let reusable = index.revision == revision
            && index.wrap_width == wrap_width
            && index.filter == *filter
            && index.consumed <= len;
        if !reusable {
            index.reset(filter, wrap_width, revision);
        }

        for i in index.consumed..=len {
            while markers
                .get(index.consumed_markers)
                .is_some_and(|&pos| pos == *line_offset + i)
            {
                index.shown.push(None);
                index.total_rows += 1;
                index.ends.push(index.total_rows as u32);
                index.consumed_markers += 1;
            }
            let Some(line) = view.lines.get(i) else {
                break;
            };
            let meta = line_meta.get(i);
            let shown = meta.and_then(|m| m.display(*json));
            if !matcher.matches_shown(line, shown)
                || (*warnings_only && !Self::is_warning_or_error_line(*json, line, meta))
            {
                continue;
            }
            index.lines.push(index.shown.len() as u32);
            index.shown.push(Some(i as u32));
            let display = shown.unwrap_or(line);
            index.total_rows += logs::display_height(display, wrap_width);
            index.ends.push(index.total_rows as u32);
        }
        index.consumed = len;
        index
    }

    /// Title label for the active lookback, if any.
    pub fn anchor_label(&self) -> Option<String> {
        let secs = self.since_anchor?;
        if secs == 0 {
            return Some("tail".into());
        }
        for (unit, scale) in [("d", 86_400), ("h", 3600), ("m", 60), ("s", 1)] {
            if secs % scale == 0 {
                return Some(format!("{}{unit}", secs / scale));
            }
        }
        None
    }
}

/// A comparable value for one cell, so columns sort numerically where it makes
/// sense (RESTARTS, CPU, AGE…) and lexically otherwise (NAME, STATUS…).
#[derive(Clone)]
enum SortKey {
    Num(f64),
    Text(Rc<str>),
}

impl From<crate::views::SortValue> for SortKey {
    fn from(v: crate::views::SortValue) -> Self {
        match v {
            crate::views::SortValue::Num(n) => SortKey::Num(n),
            crate::views::SortValue::Text(t) => SortKey::Text(t.into()),
        }
    }
}

impl SortKey {
    fn cmp_to(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (SortKey::Num(a), SortKey::Num(b)) => {
                let norm = |x: f64| if x == 0.0 { 0.0 } else { x };
                norm(*a).total_cmp(&norm(*b))
            }
            (SortKey::Text(a), SortKey::Text(b)) => natural_cmp(a, b),
            // Mixed kinds shouldn't occur within one column; keep it stable.
            (SortKey::Num(_), SortKey::Text(_)) => Ordering::Less,
            (SortKey::Text(_), SortKey::Num(_)) => Ordering::Greater,
        }
    }
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let a = a.as_bytes();
    let b = b.as_bytes();
    let (mut ai, mut bi) = (0, 0);

    while ai < a.len() && bi < b.len() {
        if a[ai].is_ascii_digit() && b[bi].is_ascii_digit() {
            let a_end = digit_run_end(a, ai);
            let b_end = digit_run_end(b, bi);
            let a_sig = significant_digits(&a[ai..a_end]);
            let b_sig = significant_digits(&b[bi..b_end]);
            let ord = a_sig.len().cmp(&b_sig.len()).then_with(|| a_sig.cmp(b_sig));
            if ord != Ordering::Equal {
                return ord;
            }
            ai = a_end;
            bi = b_end;
        } else {
            let ord = a[ai].cmp(&b[bi]);
            if ord != Ordering::Equal {
                return ord;
            }
            ai += 1;
            bi += 1;
        }
    }

    match (ai == a.len(), bi == b.len()) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
        (false, false) => unreachable!(),
    }
}

fn digit_run_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    end
}

fn significant_digits(digits: &[u8]) -> &[u8] {
    let first = digits
        .iter()
        .position(|digit| *digit != b'0')
        .unwrap_or(digits.len());
    &digits[first..]
}

/// Maximum previous object revisions retained for the session diff.
const PREV_REVISIONS_MAX: usize = 256;

/// Previous revisions of objects the watch saw change, so `:diff` can show
/// previous → live for GitOps-managed objects (whose
/// `last-applied-configuration` is empty — nothing `kubectl apply`s them).
/// Bounded FIFO keyed by (kind plural, store key); survives view switches so
/// drilling away and back keeps the baseline.
#[derive(Default)]
pub(super) struct PrevRevisions {
    map: crate::store::FastMap<(String, String), Arc<DynamicObject>>,
    order: VecDeque<(String, String)>,
}

impl PrevRevisions {
    pub(super) fn insert(&mut self, kind: &str, key: &str, obj: Arc<DynamicObject>) {
        let k = (kind.to_string(), key.to_string());
        if self.map.insert(k.clone(), obj).is_none() {
            self.order.push_back(k);
            while self.order.len() > PREV_REVISIONS_MAX {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
        }
    }

    pub(super) fn get(&self, kind: &str, key: &str) -> Option<&DynamicObject> {
        self.map
            .get(&(kind.to_string(), key.to_string()))
            .map(Arc::as_ref)
    }
}

/// An object to re-select once the watch a filter change restarted has
/// listed, because the rows it was looked up in were not the final ones.
struct FilterReselect {
    generation: u64,
    key: String,
    index: usize,
}

/// The active filter string alongside its parsed form, so the grammar is
/// reparsed only when the string actually changes — never per frame or row.
struct FilterCache {
    raw: String,
    parsed: crate::filter::Structured,
}

/// Highlight positions per row name for the active filter's pattern.
///
/// The filter pass already ran the matcher over every row; without this the
/// renderer ran it again for every *visible* row on every redraw, which is
/// the same scoring work repeated at frame rate for a result that only
/// changes when the filter or the name does.
#[derive(Default)]
struct HighlightCache {
    /// The filter these entries were matched against — the whole string, so
    /// that `api` and `"api"` (a fuzzy and a literal needle of the same text,
    /// which highlight differently) cannot share entries. Anything else
    /// empties the map, invalidating every entry at once.
    filter: String,
    /// Match positions per name. `None` — the name did not match — is a real
    /// answer and is cached too, so a filter that excludes most rows does not
    /// re-run the matcher over them every frame.
    rows: crate::store::FastMap<Box<str>, Option<Rc<[usize]>>>,
}

/// The display header list, valid for the view spec and column toggles it was
/// built from.
///
/// `display_headers` is asked for the header list from a dozen places — the
/// renderer, sorting, mouse hit-testing, the copy picker, bookmarks — several
/// times per frame, and each call used to build a fresh `Vec<String>` of owned
/// headers only to read one entry out of it.
struct HeaderCache {
    /// Whether the namespace column is added before the view columns.
    namespace: bool,
    /// Bumped whenever the view spec is rebuilt.
    spec_rev: u64,
    headers: Rc<[String]>,
}

/// Memoized picker lists.
///
/// Every one of these is fuzzy-scored and sorted from scratch on each draw,
/// and again on each keystroke by the input handlers that ask it for a length,
/// a selection or a lookup — several full rebuilds per frame while a picker is
/// open.
///
/// Each memo is keyed on the inputs themselves rather than on a revision
/// counter someone has to remember to bump: comparing them is a handful of
/// string compares against no allocation, and a new writer to `ns_list` or the
/// favourites cannot leave a stale list on screen.
#[derive(Default)]
struct PickerMemos {
    namespaces: Option<NamespaceMemo>,
    contexts: Option<ContextMemo>,
    sort_entries: Option<SortEntryMemo>,
    copy_entries: Option<CopyEntryMemo>,
}

struct NamespaceMemo {
    filter: String,
    context: String,
    ns_list: Vec<String>,
    known_namespaces: [String; 2],
    favorites: Vec<String>,
    recents: Vec<String>,
    value: Rc<Vec<String>>,
}

struct ContextMemo {
    filter: String,
    ctx_list: Vec<String>,
    value: Rc<Vec<String>>,
}

struct SortEntryMemo {
    filter: String,
    /// The header list this was built from. Held as the same handle
    /// `display_headers` returns, so a hit is a pointer comparison.
    headers: Rc<[String]>,
    value: Rc<Vec<String>>,
}

struct CopyEntryMemo {
    filter: String,
    fields: Vec<(String, String)>,
    value: Rc<Vec<(String, String)>>,
}

/// Cell texts are only inserted when they are drawn, so this holds a screenful in
/// practice. The bound is here for the pathological case — a session left on
/// one filter while rows churn through it — and clearing costs one redraw's
/// worth of rematching.
const HIGHLIGHT_CACHE_LIMIT: usize = 4096;

/// Lazily-rebuilt cache of the display-ordered, filtered row keys. Recomputing
/// the sort + fuzzy filter on every `rows()` call (per frame, per keystroke) is
/// wasteful on large clusters; we rebuild only when the store or filter changes.
#[derive(Default)]
struct RowsCache {
    filter_second: i64,
    time_sensitive: bool,
    dirty: bool,
    rows_rev: u64,
    keys: Vec<RowKey>,
    cells: crate::store::FastMap<RowKey, CellCacheEntry>,
    column_widths: Option<TableWidthCache>,
    /// Keys updated since the last width measurement (`None` = unknown/bulk).
    dirty_width_keys: Option<Vec<String>>,
    /// Computed primary sort keys, valid per (sort header, resourceVersion) —
    /// a rebuild touches every object, but only changed rows re-extract.
    sort_keys: crate::store::FastMap<RowKey, SortKeyEntry>,
    /// Helm view only: the latest-revision dedup, paired with the store
    /// version it was computed from. A rebuild staled by a filter keystroke or
    /// a sort toggle leaves the store untouched, so the dedup still holds.
    helm_latest: Option<(u64, crate::store::FastSet<RowKey>)>,
}

struct TableWidthCache {
    headers: Rc<[String]>,
    filter: String,
    faults_only: bool,
    rows_rev: u64,
    offset: usize,
    visible_rows: usize,
    full_scan: bool,
    needed: Vec<u16>,
}

struct CellCacheEntry {
    plural: String,
    resource_version: Option<String>,
    cells: Vec<String>,
    status_idx: Option<usize>,
    helm_updated: Option<i64>,
    /// The revision in effect when a rollout history row was rendered; its
    /// STATUS cell is stale once that changes.
    rollout_current: Option<i64>,
    /// Per-cell character-presence masks, and their union across the row.
    /// See [`subseq_mask`]: a cheap necessary condition for a fuzzy
    /// subsequence match, used to skip cells (and whole rows) without paying
    /// for a Skim match.
    cell_masks: Vec<u64>,
    row_mask: u64,
}

/// A 64-bit "which characters occur here" summary, used as a prefilter before
/// the fuzzy matcher.
///
/// A fuzzy match is a subsequence match, so every character of the pattern
/// must occur in the haystack. If any pattern character is missing, the match
/// is impossible and Skim — which allocates and runs a DP over the pair — need
/// never be called. Bytes are folded to lowercase and bucketed mod 64, so
/// collisions only ever produce a *false positive* (the real matcher then
/// decides); a false negative is impossible, which is what makes this safe.
fn subseq_mask(s: &str) -> u64 {
    let mut m = 0u64;
    for b in s.as_bytes() {
        m |= 1u64 << (b.to_ascii_lowercase() % 64);
    }
    m
}

struct SortKeyEntry {
    header: String,
    resource_version: Option<String>,
    key: SortKey,
}

pub(crate) struct TableCellCache<'a> {
    cache: Ref<'a, RowsCache>,
}

impl TableCellCache<'_> {
    pub(crate) fn get(&self, key: &str) -> Option<(&[String], Option<usize>)> {
        self.cache
            .cells
            .get(key)
            .map(|entry| (entry.cells.as_slice(), entry.status_idx))
    }

    pub(crate) fn helm_updated(&self, key: &str) -> Option<i64> {
        self.cache
            .cells
            .get(key)
            .and_then(|entry| entry.helm_updated)
    }
}

/// Maximum root views kept in the `[`/`]` history.
const HISTORY_MAX: usize = 50;

/// Maximum view snapshots kept for instant redisplay when navigating back to
/// a recently-watched view (least-recently-used beyond this).
const VIEW_CACHE_MAX: usize = 8;

/// Second, and in practice the binding, bound on the view cache: the total
/// objects it may retain across all snapshots. A view-count cap is not a
/// memory cap — on a large cluster eight snapshots of a 2,000-pod view cost
/// roughly eight times one snapshot. Objects are `Arc`-shared with the live
/// store, so the live view is nearly free; this bounds the *departed* ones.
const VIEW_CACHE_MAX_OBJECTS: usize = 10_000;

/// Identity of a watch scope, used to key cached view snapshots. Two visits
/// with the same key list exactly the same server-side set, so the previous
/// rows are safe to show while the fresh watch syncs. `labels`/`fields` are
/// the *merged* selectors the watch was started with (drill-down + `-l`/`-f`
/// filter terms).
#[derive(Clone, PartialEq, Eq, Hash)]
struct ViewKey {
    resource: GroupVersionResource,
    kind_plural: String,
    namespace: String,
    namespaces: Vec<String>,
    labels: Option<String>,
    fields: Option<String>,
}

/// One root view for the `[`/`]` history: which kind was listed in which
/// namespace, including its filter. The breadcrumb stack handles drill scopes.
#[derive(Clone, PartialEq, Eq)]
struct ViewEntry {
    kind_plural: String,
    kind_group: String,
    kind_version: String,
    kind_name: String,
    synthetic_api_resources: bool,
    namespace: String,
    filter: String,
    layout: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerScope {
    pub kind: String,
    pub name: String,
    pub uid: Option<String>,
}

impl OwnerScope {
    /// Like [`Self::owns`], but only through an owner reference carrying this
    /// scope's UID: no name-prefix fallback for orphans.
    pub fn owns_strictly(&self, obj: &DynamicObject) -> bool {
        let Some(uid) = &self.uid else {
            return false;
        };
        obj.metadata
            .owner_references
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|r| {
                r.kind.eq_ignore_ascii_case(&self.kind) && r.name == self.name && r.uid == *uid
            })
    }

    pub fn owns(&self, obj: &DynamicObject) -> bool {
        let refs = obj.metadata.owner_references.as_deref().unwrap_or_default();
        if refs.is_empty() {
            let prefix = format!("{}-", self.name);
            return obj
                .metadata
                .name
                .as_deref()
                .is_some_and(|n| n.starts_with(&prefix));
        }
        refs.iter().any(|r| {
            r.kind.eq_ignore_ascii_case(&self.kind)
                && r.name == self.name
                && match &self.uid {
                    Some(uid) if !r.uid.is_empty() => r.uid == *uid,
                    _ => true,
                }
        })
    }
}

/// A saved view, pushed onto the stack when drilling down.
struct Frame {
    kind: Option<Kind>,
    kind_plural: String,
    namespace: String,
    labels: Option<String>,
    fields: Option<String>,
    owner: Option<OwnerScope>,
    rollout_managed: Option<String>,
    filter: String,
    scope_label: Option<String>,
    selected: Option<usize>,
    workloads: Option<workloads::WorkloadsView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SortOrigin {
    Unset,
    Configured,
    Selected { header: String, desc: bool },
    Cleared,
}

/// One node debugger pod launched by sofka during this session, tracked by its
/// unique `-c` container name so `:debug-clean` only deletes sofka's own pods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedNodeDebugger {
    pub namespace: String,
    pub node: String,
    pub container: String,
}

pub struct App {
    pub cluster: Cluster,
    pub store: Store,
    pub kind: Option<Kind>,
    pub kind_plural: String,
    /// Active namespace; empty string means "all namespaces".
    pub namespace: String,
    namespace_patterns: HashMap<String, Vec<String>>,
    namespace_request: u64,
    /// Each failing namespace's watch error and what its request ran into.
    namespace_errors: HashMap<String, (String, WatchFailure)>,
    pub labels: Option<String>,
    pub fields: Option<String>,
    pub owner: Option<OwnerScope>,
    /// The Flux or Argo CD owner of the workload whose rollout history is
    /// open, named in the rollback confirmation.
    rollout_managed: Option<String>,
    /// The revision in effect, keyed by the watch generation and store
    /// version it was computed for.
    rollout_current_cache: std::cell::Cell<Option<(u64, u64, Option<i64>)>>,
    /// The latest rollback preview request; an older one's diff is dropped.
    rollout_preview: u64,
    /// Drill-down breadcrumb shown in the header, e.g. "deploy/foo".
    pub scope_label: Option<String>,

    pub generation: u64,
    gen_flag: Arc<AtomicU64>,
    /// Clock readings from the previous tick, compared to spot a wake.
    resume_clock: Option<resume::Clock>,
    /// Why the watch must restart once the table is showing: a wake, or a
    /// renewed client.
    resume_pending: Option<&'static str>,
    /// The renewal in flight. Its result applies only while this is still
    /// set; a context switch clears it.
    credential_attempt: Option<u64>,
    /// Renewals started this session, numbering each attempt.
    credential_attempts: u64,
    /// The server refused the exec-issued credentials; renew on the next
    /// tick whatever the certificate's expiry says.
    credential_rejected: bool,
    /// The renewal in flight is for an expiring certificate, which a
    /// recovered watch does not make unnecessary.
    credential_attempt_for_expiry: bool,
    /// No renewal attempt before this monotonic instant.
    credential_retry_at: Option<std::time::Instant>,
    /// Why the last renewal failed. Watch failures show it instead of the
    /// transport error, which never names the expired certificate.
    credential_error: Option<String>,
    /// Context currently being connected to, paired with the generation that
    /// owns its eventual result.
    context_switch_target: Option<(u64, String)>,
    /// Explicit launch scope, consumed by the first successful picker connection.
    launch_namespace: Option<String>,
    pub tasks: Vec<JoinHandle<()>>,
    pub tx: Sender<Msg>,
    /// Ordered off-thread persistence for small UI state files. `None` keeps
    /// unit tests and degraded startup on the synchronous fallback.
    pub state_writer: Option<crate::state_writer::StateWriter>,
    stack: Vec<Frame>,
    /// Scope of the running watch, so its rows can be stashed under the right
    /// key when the user navigates away.
    watch_key: Option<ViewKey>,
    /// Snapshots of recently-left views: shown instantly (marked syncing) when
    /// the user navigates back, while the fresh watch relists in the
    /// background. Bounded by [`VIEW_CACHE_MAX`]; cleared on context switch.
    view_cache: HashMap<ViewKey, crate::store::Items>,
    /// LRU order for [`Self::view_cache`] (front = oldest).
    view_cache_order: VecDeque<ViewKey>,
    /// Browser-style history of root views for `[`/`]`: every root switch
    /// (kind and/or namespace) is recorded; navigating with `[`/`]` moves the
    /// cursor without re-recording, and a fresh switch truncates the forward
    /// tail — exactly like browser history.
    history: Vec<ViewEntry>,
    history_pos: usize,

    pub mode: Mode,
    pub table_state: TableState,
    pub table_page_rows: usize,
    pub picker_page_items: usize,
    /// Row keys (`ns/name`) marked for bulk actions via SPACE. Cleared whenever
    /// the view is (re)watched. Bulk actions target this set if non-empty, else
    /// the current selection.
    pub marked: HashSet<String>,
    /// Row key of the last row marked with SPACE; `ctrl-space` marks from here.
    mark_anchor: Option<String>,
    range_selection: Option<RangeSelection>,
    /// Column index (into the displayed headers) to sort the table by, or
    /// `None` for the natural namespace/name order.
    pub sort_column: Option<usize>,
    sort_origin: SortOrigin,
    pub sort_desc: bool,
    /// Horizontal offset in terminal cells after NAMESPACE/NAME.
    /// The renderer clamps this when the viewport or columns change.
    pub col_offset: usize,
    pub col_scroll_max: usize,
    pub filter: String,
    pub faults_only: bool,
    /// Set while the `:workloads` view is open.
    workloads: Option<workloads::WorkloadsView>,
    ns_resources: ns_resources::State,
    /// The kind of the workloads row the running action started on. Dialogs
    /// and prompts it opens act on this kind, never on whatever row the
    /// cursor sits on by the time they are answered.
    workload_focus: Option<Kind>,
    /// Marked workloads rows of other kinds the running action leaves out.
    workload_skipped: usize,
    /// Appended to the delete confirmation each time it is rebuilt.
    confirm_note: String,
    /// Parsed form of `filter`, refreshed lazily when the string changes so
    /// neither row matching nor rendering reparses it per frame.
    filter_cache: RefCell<FilterCache>,
    /// Fuzzy highlight positions per visible row name, valid for the needle
    /// they were matched against.
    highlight_cache: RefCell<HighlightCache>,
    /// Memoized `display_headers()`, rebuilt when the spec or the column
    /// toggles change.
    header_cache: RefCell<Option<HeaderCache>>,
    /// Memoized picker lists, each valid for the inputs it was built from.
    picker_memos: RefCell<PickerMemos>,
    /// Bumped on every view-spec rebuild, so caches derived from the spec can
    /// tell that it moved.
    spec_rev: u64,
    /// Namespace in effect during the last view-spec rebuild, so namespace
    /// switches (including `0` all-namespaces) reset configured view sorts.
    spec_namespace: String,
    /// Server-side selectors (`-l`/`-f` filter terms) the running watch was
    /// started with. Compared against the parsed filter to know when a
    /// restart is needed and to mark the filter as server-side in the UI.
    applied_filter_labels: Option<String>,
    applied_filter_fields: Option<String>,
    pending_resource_query: Option<crate::filter::ResourceQuery>,
    /// A kubeconfig snapshot for Argo CD destination resolution, in place of
    /// reading the file — tests set it, so resolution does not depend on the
    /// developer's kubeconfig.
    #[cfg(test)]
    pub(super) context_index_override: Option<crate::k8s::ContextIndex>,
    pending_argocd_target: Option<argocd::RemoteJump>,
    /// Where `esc` goes back to while a view a jump opened is on screen.
    argocd_return: Option<argocd::ArgocdReturn>,
    pending_argocd_return: Option<argocd::ArgocdReturn>,
    /// Selected when the reopened Argo CD view reports.
    argocd_reselect: Option<usize>,
    pub command: String,
    pub cmd_suggestions: Vec<Suggestion>,
    pub cmd_sel: usize,
    /// The highlight was moved since the suggestions were last rebuilt, so
    /// Enter runs it instead of an exact name in the typed text.
    cmd_navigated: bool,
    pub scrollbar_activity: Option<std::time::Instant>,
    pub flash: String,
    pub flash_err: bool,
    pub(super) watch_error_flash: Option<String>,
    /// Last flash text observed by [`App::expire_flash`], so a change can be
    /// detected (and re-timestamped) without touching every call site that
    /// sets `flash` directly.
    pub(super) flash_seen: String,
    pub(super) flash_since: std::time::Instant,
    /// Keeps the current flash on screen indefinitely. Only the welcome hint
    /// starts sticky; the first flash that replaces it clears the flag, so no
    /// call site has to.
    pub(super) flash_sticky: bool,
    /// Monotonic source for asynchronous status-bar ownership claims.
    pub(super) next_status_claim: u64,
    /// Current claim and the exact text it owns. Comparing the text makes a
    /// direct status assignment invalidate the claim even before the next
    /// expiry tick observes that assignment.
    pub(super) status_claim: Option<ActiveStatusClaim>,
    /// Last action failure, recorded even when a newer operation owned the
    /// status bar and the message could not be shown. Surfaced by `:debug`
    /// so a failure is never lost outright.
    pub last_action_error: Option<String>,

    pub detail: Scrollable,
    pub document_fullscreen: bool,
    pub(super) describe_source: Option<(crate::store::StatusClaim, Vec<String>)>,
    pub native_describe: bool,
    pub native_describe_override: bool,
    pub refresh_task: Option<tokio::task::JoinHandle<()>>,
    managed_fields_task: Option<JoinHandle<()>>,
    document_reload_task: Option<JoinHandle<()>>,
    document_edit_task: Option<JoinHandle<()>>,
    document_edit_request: u64,
    yaml_edit: Option<yaml_edit::YamlEdit>,
    secret_edit: Option<secret_edit::SecretEdit>,
    /// `:config edit` is waiting for the editor to close.
    config_edit: bool,
    reload_after_suspend: bool,
    pub(super) refresh_generation: u64,
    document_source: Option<refresh::RefreshSource>,
    describe_task: Option<JoinHandle<()>>,
    cross_diff_request: u64,
    cross_diff_task: Option<JoinHandle<()>>,
    cross_diff_claim: Option<StatusClaim>,
    #[cfg(test)]
    pub(super) cross_diff_connector: Option<CrossDiffConnector>,
    explain_refresh_source: Option<refresh::RefreshSource>,
    explain_task: Option<JoinHandle<()>>,
    /// Search query for the help view (`?`), which has no backing
    /// [`Scrollable`] — its lines are built at render time.
    pub help_filter: String,
    pub(crate) help_cache: Option<crate::ui::HelpCache>,
    /// Which view help was opened from, so closing it returns to that view.
    pub help_return: Mode,
    /// First visible line of the help view (`?`).
    pub help_scroll: u16,
    /// Scroll to the `help_return` view's section on the next render.
    pub help_find_section: bool,
    /// Maximum help offset, calculated during rendering.
    pub help_max_scroll: u16,
    /// Number of visible help content rows, recorded during rendering.
    pub help_viewport_h: u16,
    /// Which doc view (`Detail`/`Diff`/`Events`/`Help`) the `/` search prompt
    /// was opened from, so the renderer keeps drawing it underneath and
    /// enter/esc return to it.
    pub doc_filter_return: Mode,
    /// Which navigation view the `:` command palette was opened from, so esc
    /// returns there and the renderer keeps drawing it underneath the popup.
    pub palette_return: Mode,
    pub logs: LogsView,

    pub ns_list: Vec<String>,
    pub ns_state: ListState,
    /// Namespaces pinned to the top of the switcher (config `favorite_namespaces`),
    /// re-applied on context switch and `:reload`.
    pub namespace_favorites: Vec<String>,
    /// Session-local recently-selected namespaces, newest first, per context.
    pub recent_namespaces: HashMap<String, VecDeque<String>>,
    /// Type-to-filter buffer for the namespace switcher; also accepted verbatim
    /// (freeform) so you can switch to a namespace that isn't listed (e.g. when
    /// cluster-wide namespace listing is restricted).
    pub ns_filter: String,

    pub ctx_list: Vec<String>,
    pub ctx_state: ListState,
    /// Type-to-filter buffer for the context switcher. Plain action keys remain
    /// available until filtering starts.
    pub ctx_filter: String,
    pub(crate) ctx_reload: bool,
    /// Whether the context switcher is accepting filter input (started by
    /// typing or explicitly with `/` for names that begin with an action key).
    pub ctx_filtering: bool,
    pub sort_picker_state: ListState,
    /// Type-to-filter buffer for the sort-column picker.
    pub sort_picker_filter: String,
    pub copy_picker_state: ListState,
    /// Type-to-filter buffer for the copy-field picker.
    pub copy_picker_filter: String,
    /// The selected row's `(header, value)` pairs, captured when the copy
    /// picker opens so a watch update can't shift entries mid-pick.
    pub copy_picker_fields: Vec<(String, String)>,
    /// All kubeconfig context names, cached once at startup for `:ctx <name>`
    /// palette completion (the switcher popup uses `ctx_list`).
    pub all_contexts: Vec<String>,
    /// User aliases from config, re-applied when switching context.
    pub user_aliases: HashMap<String, String>,
    /// User-defined shell-out plugins.
    pub plugins: Vec<crate::config::Plugin>,
    pub(crate) plugin_activity: Option<plugins::PluginActivity>,
    pub(super) plugin_task: Option<crate::plugins::Task>,
    pub(super) plugin_run: u64,
    pub(super) plugin_claim: Option<StatusClaim>,
    /// Saved navigation commands (`[[bookmarks]]`), re-applied on context
    /// switch and `:reload`.
    pub bookmarks: Vec<crate::config::Bookmark>,
    /// A bookmark waiting for an in-flight context switch to land before its
    /// resource/namespace/filter/sort are applied.
    pub pending_bookmark: Option<crate::config::Bookmark>,
    /// Saved workspaces (`[[workspaces]]`), re-applied on context switch and
    /// `:reload`.
    pub workspaces: Vec<crate::config::Workspace>,
    /// Declarative guardrails (`[[guardrails]]`), re-applied on context switch
    /// and `:reload`.
    pub guardrails: Vec<crate::config::Guardrail>,
    /// Ephemeral-debug-container defaults (`[debug]`) for `:debug`, re-applied
    /// on context switch and `:reload`.
    pub debug: crate::config::DebugConfig,
    /// Node debugger pods launched this session, with their unique container
    /// name so `:debug-clean` only deletes pods sofka created. Cleared on
    /// context switch.
    pub launched_node_debuggers: Vec<LaunchedNodeDebugger>,
    /// Diagnostic-bundle (`:bundle`) options, re-applied on context switch and
    /// `:reload`.
    pub bundle_cfg: crate::config::BundleConfig,
    /// Log-view options (`[logs]`), re-applied on context switch and `:reload`.
    pub logs_cfg: crate::config::LogsConfig,
    /// Cross-context fleet dashboard config (`[fleet]`).
    pub fleet_cfg: crate::config::FleetConfig,
    /// Fleet dashboard rows (one per configured context), filled in as each
    /// context's summary lands.
    pub fleet_rows: Vec<crate::fleet::FleetRow>,
    pub fleet_state: ListState,
    /// Fleet membership marks (`space` in the context switcher), overlaying
    /// `[fleet] contexts`. Persisted to `fleet_marks_path` on every toggle.
    pub fleet_marks: crate::fleet::FleetMarks,
    /// Where fleet marks persist (`<state-dir>/fleet.toml`, set at startup);
    /// `None` (tests) keeps them in memory only.
    pub fleet_marks_path: Option<std::path::PathBuf>,
    /// Remembered sort per kind (`S`/`I`/header click), restored on every
    /// view start. Persisted to `sort_memory_path` on every change.
    pub sort_memory: crate::sortmem::SortMemory,
    pub remember_sort: bool,
    /// Steps per received mouse wheel event (`mouse_scroll_lines`, default 3).
    pub mouse_scroll_lines: u16,
    /// Session setting for mouse capture, initialized from the startup config.
    pub mouse_enabled: bool,
    /// Where remembered sorts persist (`<state-dir>/sort.toml`, set at
    /// startup); `None` (tests) keeps them in memory only.
    pub sort_memory_path: Option<std::path::PathBuf>,
    /// Last namespace picked per context (`n`/`0`/`:ns`/`:<kind> <ns>`),
    /// restored at launch and on `:ctx`. Persisted to `namespace_memory_path`
    /// on every pick.
    pub namespace_memory: crate::nsmem::NamespaceMemory,
    /// Where remembered namespaces persist (`<state-dir>/namespaces.toml`,
    /// set at startup); `None` (tests) keeps them in memory only.
    pub namespace_memory_path: Option<std::path::PathBuf>,
    /// Global fuzzy-find (`:find`) results and picker cursor.
    pub find_items: Vec<crate::store::FindItem>,
    pub find_state: ListState,
    pub find_query: String,
    find_claim: Option<StatusClaim>,
    /// The last bundle assembled by `:bundle`, previewed in the detail view and
    /// written to disk by `:bundle-save`: `(filename, text)`.
    pub pending_bundle: Option<(String, String)>,
    /// Session-local log of mutating actions taken (`:journal`).
    pub journal: crate::journal::Journal,
    /// Count of watch/stream errors seen this session, for `:info` diagnostics.
    pub watch_errors: u64,
    /// Times a watch re-listed after a completed sync this session. Routine in
    /// small numbers (the API server ages resource versions out); a climbing
    /// count next to a flat error count is the signature of a flaky connection
    /// rather than a broken one, which is why `:info` reports them apart.
    pub watch_reconnects: u64,
    /// RBAC refused a watch behind the current view, which now polls with a
    /// list instead. Cleared with the generation that started it.
    pub watch_polling: bool,
    /// The most recent error message, for `:info` diagnostics.
    pub last_error: Option<String>,
    /// The most recent failure to persist a small UI-state file (namespace,
    /// sort, fleet marks). Kept apart from [`Self::last_error`], which `:info`
    /// reports under watch health — a disk problem is not a watch problem.
    pub last_state_write_error: Option<String>,
    /// Whether the Metrics API has ever returned data this session.
    pub metrics_seen: bool,
    /// The metrics poll's most recent failure (`None` while it works), for
    /// `:info` — a broken metrics-server must not read as "usage is zero".
    pub metrics_error: Option<String>,
    /// A workspace waiting for an in-flight context switch before it opens.
    pub pending_workspace: Option<crate::config::Workspace>,
    /// The workspace currently being cycled with `Tab`/`Shift-Tab`, if any.
    pub active_workspace: Option<ActiveWorkspace>,
    /// Resource plurals the user may list (None = unknown/all). "*" = all.
    rbac_allowed: Option<HashSet<String>>,
    last_rbac_ns: Option<String>,

    pub container_list: Vec<String>,
    pub container_state: ListState,
    container_pod: Option<(String, String)>, // (ns, name)
    /// Declared requests/limits for the pod shown by the container picker,
    /// keyed by container name. Drives the request/limit percentage columns.
    pub container_resources: HashMap<String, crate::columns::ContainerResources>,
    pub(crate) container_details: HashMap<String, containers::ContainerDetails>,
    /// QoS class of the pod shown by the container picker (empty if unknown).
    pub container_qos: String,

    /// Cursor into [`FLUX_MENU_ITEMS`] / [`CRONJOB_MENU_ITEMS`] for the `t`
    /// action menu (Flux suspend/resume, CronJob trigger/suspend/resume).
    pub flux_menu_state: ListState,

    /// Cursor into [`TRANSFER_MENU_ITEMS`] for the pod file-transfer menu
    /// (`t` on a pod), and the `(ns, pod, container)` it acts on.
    pub transfer_menu_state: ListState,
    pub transfer_target: Option<(String, String, Option<String>)>,

    /// Copies running in the background (`c` in the PVC browser, `t` on a
    /// pod), and how far each has got. One entry per copy, so copies of two
    /// different rows draw two bars; two copies of the *same* row draw the
    /// older one's, there being one size column to draw in.
    pub(crate) transfers: Vec<TransferProgress>,

    /// Split-pane PVC browser state (`x` on a PVC row, `:pvc-explore`).
    pub pvc: PvcExplore,
    /// Local manifest browser state (`:dir`).
    pub dir: dir::DirBrowser,
    /// `[pvc_explore]` helper-pod defaults.
    pub pvc_cfg: crate::config::PvcExploreConfig,

    /// Where a confirm/guardrail overlay returns to once it is answered. Only
    /// the PVC browser sets it away from the table: every other guarded action
    /// is launched from the table and returns there.
    pub(super) confirm_return: Mode,
    /// The generation that last offered to authenticate an exec plugin that
    /// needs input, so a retrying watch asks once instead of on every error.
    auth_offered: Option<u64>,

    /// Native background port-forwards started with `f`/`F` or `[[forwards]]`.
    /// Viewed/stopped via `:pf`; cancelled automatically on drop.
    pub port_forwards: Vec<PortForward>,
    /// Live cluster client broadcast to native port-forward backends so exec
    /// credential renewal takes effect without recreating forwards.
    pub(super) pf_client: tokio::sync::watch::Sender<kube::Client>,
    /// Injectable spawner for native port-forward handles. Tests override this
    /// to avoid binding sockets or contacting a cluster.
    pf_spawner: PortForwardSpawner,
    /// Injectable local-port check for the port-forward preflight.
    pf_port_binder: PortBinder,
    pub pf_state: ListState,
    /// Port-forward picker (`f`): the declared ports of the selected object,
    /// each as a `LOCAL:REMOTE` string, plus a trailing "Custom…" entry.
    pub pf_picker_items: Vec<String>,
    /// Whether each declared mapping's local port was already bound on both
    /// loopback addresses when the picker opened.
    pub pf_picker_in_use: Vec<bool>,
    pub pf_picker_state: ListState,
    /// The `(ns, name)` target the port-forward picker is acting on.
    pub(super) pf_picker_target: Option<(String, String)>,
    pub(super) action_menu_targets: Vec<(String, String)>,
    pub(super) action_menu_objects: Vec<DynamicObject>,
    /// Explicit kind for the open `t` action menu (`None` falls back to
    /// `self.kind`), so `:argocd` can target a child Application even when the
    /// underlying table holds an ApplicationSet or workload.
    pub(super) action_menu_kind: Option<Kind>,
    /// Mode to return to when the `t` action menu closes or runs an action.
    pub(super) action_menu_return: Mode,
    /// Managed resources targeted when the open action menu is an Argo CD
    /// selective sync (`s` in `:argocd`). Empty for regular `t` menus.
    pub(super) action_menu_selective: Vec<crate::argocd::ResourceRef>,
    /// Saved `[[forwards]]` from config: shown in `:pf` even while stopped,
    /// startable with one keystroke, autostarted on connect when configured.
    pub forwards_cfg: Vec<crate::config::Forward>,
    /// `[notify]` delivery options (bell, desktop-notification protocol).
    pub notify_cfg: crate::config::NotifyConfig,
    /// Effective bindings for all input modes.
    pub keymap: Keymap,

    pub skin_list: Vec<String>,
    pub skin_state: ListState,
    /// Skin name and palette active when the `:skin` picker opened, restored
    /// when the picker is dismissed without accepting a preview.
    pub skin_preview_origin: Option<(Option<String>, crate::theme::Palette)>,
    /// Saved snapshots for the `:snapshots` browser: `(path, display label)`,
    /// newest first. Rebuilt each time the browser opens.
    pub snapshot_list: Vec<(std::path::PathBuf, String)>,
    pub snapshot_state: ListState,
    /// Per-swatch color overrides from config, re-applied when switching skins.
    pub skin_colors: HashMap<String, String>,
    /// Config loader kept for the session so `:ctx` switches can re-resolve
    /// per-cluster/per-context override files against the new context.
    pub config: crate::config::ConfigLoader,
    /// Skin for contexts without an override: config `skin.name` (or the
    /// auto-detected default), replaced by a manual `:skin` choice.
    pub session_skin: Option<String>,
    /// Name of the palette currently installed (session skin or a per-context
    /// override), shown by `:config`. `None` until any skin is applied.
    pub active_skin: Option<String>,
    /// Validation problems from the most recent config (re)load — invalid
    /// base config, skipped override layers, bad skin values. Shown by
    /// `:config`; replaced wholesale on every `:reload`.
    pub config_warnings: Vec<String>,
    /// Effective read-only mode: mutating actions are refused with a flash.
    pub readonly: bool,
    /// Session-wide pin from `--readonly`/`--write`; wins over any config
    /// `readonly` value on every context switch. `None` = config decides.
    pub readonly_override: Option<bool>,
    /// The active context's `[context_badge]`, shown in the header.
    pub context_badge: Option<crate::config::ContextBadge>,
    /// Badges for `:ctx` picker rows, keyed by context name. Resolved
    /// off-thread after the context list arrives.
    pub ctx_badges: HashMap<String, crate::config::ContextBadge>,
    /// Bumped per badge resolution so only the latest result lands.
    pub(crate) ctx_badge_request: u64,

    /// Current images aligned with `container_list`, for the Set-Image picker.
    pub image_values: Vec<String>,
    /// (namespace, name, plural) of the object being re-imaged.
    image_target: Option<(String, String, String)>,

    /// Latest metrics snapshot: "ns/name" (pods) or "name" (nodes) -> (cpu_m, mem_bytes).
    pub metrics: HashMap<String, (i64, i64)>,
    /// Latest pod-container metrics: "ns/pod/container" -> (cpu_m, mem_bytes).
    pub container_metrics: HashMap<String, (i64, i64)>,
    pub(crate) container_history: metrics_history::ContainerHistory,
    pub(crate) node_history: metrics_history::NodeHistory,
    /// Latest pod count and committed requests and limits per node. `None`
    /// until the first successful pods list, so "no data yet" renders as "-"
    /// instead of a misleading 0.
    pub node_loads: Option<HashMap<String, crate::columns::NodeLoad>>,

    pub pulse: Pulse,
    pub xray_items: Vec<XrayItem>,
    pub xray_state: ListState,
    /// Findings from the explain-unhealthy view, and the row cursor over them
    /// (used to jump to the evidence behind a line).
    pub explain_items: Vec<crate::explain::Finding>,
    /// Pods gathered with the findings, so `l` on a pod finding can stream
    /// its default container.
    explain_pods: Vec<DynamicObject>,
    pub explain_state: ListState,
    explain_selection_lost: bool,
    pub explain_title: String,
    /// Line wrap for the findings views (explain, GitOps, Argo CD). On by
    /// default: a finding's message usually ends in the part that says what
    /// to fix, so clipping it at the right edge hides the answer.
    pub findings_wrap: bool,
    pub findings_scroll: FindingsScroll,
    /// The object the explain view is investigating, kept so `r` can re-gather.
    pub explain_source: Option<DynamicObject>,
    /// Latest Explain request, independent of the table watch generation.
    explain_request: u64,
    /// Latest namespace-list fetch issued.
    ns_list_request: u64,
    /// Newest namespace-list fetch applied; answers older than it are dropped.
    ns_list_applied: u64,
    explain_claim: Option<StatusClaim>,
    /// Parent of the explain view. Kept separately because an evidence view
    /// (logs/events) temporarily uses `return_mode` to return to Explain.
    explain_return: Mode,
    pub rbac: rbac::State,
    /// Adjacent view: the connected objects, cursor, title, and the object
    /// they were gathered for (kept so `r` can re-gather).
    pub adjacent_items: Vec<crate::store::AdjacentItem>,
    pub adjacent_state: ListState,
    pub adjacent_title: String,
    pub adjacent_source: Option<DynamicObject>,
    adjacent_request: u64,
    child_request: u64,
    child_task: Option<JoinHandle<()>>,
    pub child_status: String,
    pub adjacent_warning: Option<String>,
    adjacent_claim: Option<StatusClaim>,
    /// Parent of the adjacent view, kept separately because a YAML/describe
    /// opened from it uses `return_mode` to come back to the list.
    adjacent_return: Mode,
    /// GitOps view: the reconciliation-chain findings, cursor, title, and the
    /// object being investigated (kept so `r` can re-gather).
    pub gitops_items: Vec<crate::explain::Finding>,
    pub gitops_state: ListState,
    pub gitops_title: String,
    pub gitops_source: Option<DynamicObject>,
    /// Kind of `gitops_source` when `:gitops` opened, so `r` refreshes the
    /// right resource even from `:workloads`.
    gitops_source_kind: Option<Kind>,
    /// Latest GitOps request, independent of the table watch generation.
    gitops_request: u64,
    gitops_claim: Option<StatusClaim>,
    /// Argo CD view: the Application findings, cursor, title, and the
    /// Application being inspected (kept so `r` can re-gather).
    pub argocd_items: Vec<crate::explain::Finding>,
    pub argocd_state: ListState,
    pub argocd_title: String,
    pub argocd_source: Option<DynamicObject>,
    /// Kind of `argocd_source` when `:argocd` opened, so `r`, follow ticks,
    /// and jumps work accurately from `:workloads`.
    argocd_source_kind: Option<Kind>,
    /// The resolved Application or ApplicationSet displayed by `:argocd`, so
    /// row-0 `t` and `s` selective sync work even when `:argocd` was opened
    /// from a managed object.
    pub argocd_subject: Option<crate::argocd::ArgocdSubject>,
    /// Where the inspected Application deploys, so the view can say where a
    /// managed resource lives when it is not in this cluster.
    pub argocd_destination: crate::argocd::Destination,
    /// Latest Argo CD request, independent of the table watch generation.
    argocd_request: u64,
    argocd_claim: Option<StatusClaim>,
    /// The inspected Application's managed resources, kept for their API
    /// groups.
    pub argocd_resources: Vec<crate::argocd::ManagedResource>,
    /// Managed resources marked with `space` inside `:argocd`, separate from
    /// table marks so actions in `:argocd` never clear table selection.
    pub argocd_marked: HashSet<crate::argocd::ResourceRef>,
    /// Managed-resource rows whose `ownerReferences` descendants are shown
    /// inline, keyed by position in `status.resources[]` and carrying the
    /// request that may fill them, so a superseded expansion is dropped.
    argocd_expanded: HashMap<usize, u64>,
    /// Latest child-expansion request, so a slow one can't land after a
    /// collapse or a re-gather.
    argocd_children_request: u64,
    argocd_children_claims: Vec<StatusClaim>,
    /// Claim held while searching for what is making an Application unhealthy.
    argocd_cause_claim: Option<StatusClaim>,
    /// A gather is in flight, quiet or not.
    argocd_pending: bool,
    /// The last report showed a sync in flight, so the view keeps re-reading.
    argocd_following: bool,
    argocd_gathered_at: Option<std::time::Instant>,
    /// What the last cause search found, shown again by the follow-up reads
    /// of a running sync instead of searching on every one.
    /// `None` until a search has run for the state on screen.
    argocd_causes: Option<Vec<crate::explain::Finding>>,
    /// Claims for Argo CD actions started from the `:argocd` view, so a quiet
    /// refresh runs once the patch succeeds.
    argocd_refresh_claims: HashSet<StatusClaim>,
    /// Session-local per-object state-change history, fed by the table watch.
    pub timeline: crate::timeline::Timeline,
    /// Table geometry from the last frame, for mouse hit-testing. A RefCell
    /// because the renderer records it while the frame still borrows rows.
    pub(super) table_hit: RefCell<Option<mouse::TableHit>>,
    /// Active `:notify` watches, keyed by `plural/ns/name`. Each is its own
    /// single-object background watcher, deliberately NOT in [`Self::tasks`]:
    /// a notify must survive `bump_generation` (view switches) and fire from
    /// anywhere until toggled off or the context changes.
    pub(super) notify_tasks: HashMap<String, tokio::task::JoinHandle<()>>,
    /// Bounds concurrent notifier subprocesses spawned by [`Self::run_notify_command`].
    pub(super) notify_permits: Arc<tokio::sync::Semaphore>,
    /// PVC-explore helper pods created this session, tracked immediately on
    /// creation with their originating `Client` and active transfer ref-counts.
    pvc_helpers: pvcexplore::PvcHelperRegistry,
    /// The `:notify <text>` note per active watch, same keys as
    /// [`Self::notify_tasks`]. Prepended to that watch's messages.
    pub(super) notify_notes: HashMap<String, String>,
    /// Lifecycle shared by notification watchers and their messages. Unlike
    /// the view generation, this advances only when the cluster context changes.
    pub(super) notify_epoch: u64,
    /// Advances when the cluster context changes. Tags API discovery reruns
    /// so a result for the previous cluster is dropped.
    pub(super) context_epoch: u64,
    /// When the last miss-triggered API discovery started or finished.
    pub(super) last_rediscovery: Option<std::time::Instant>,
    /// The `:` lookup waiting on that discovery, with the view generation it
    /// was made in.
    pending_rediscovery: Option<(u64, rediscovery::Retry)>,
    /// The latest miss-triggered API discovery. Results of earlier runs are
    /// dropped, so each retry is answered by its own discovery.
    pub(super) rediscovery_request: u64,
    /// Separate counter for `:api-resources` background refreshes so opening
    /// or refreshing `:api-resources` does not cancel an in-flight miss
    /// rediscovery (or vice versa).
    pub(super) api_resources_request: u64,
    /// Notifications waiting for the main loop to deliver (bell, desktop
    /// escape sequence, notifier subprocess). Drained once per frame and
    /// joined, so a burst arriving in one batch is one delivery — sinks
    /// rate-limit rapid-fire notifications.
    pub(super) pending_notify: Vec<String>,
    /// Previous object revisions for the session diff (`:diff` fallback).
    pub(super) prev_revisions: PrevRevisions,
    /// The `(plural, row_key)` the timeline view is showing, and its cursor.
    pub timeline_target: Option<(String, String)>,
    pub timeline_state: ListState,

    pub drain: drain::DrainState,
    pub popup_scroll: usize,
    pub popup_max_scroll: usize,
    pub popup_viewport: usize,
    pub confirm_label: String,
    confirm_action: Option<ConfirmAction>,
    confirm_epoch: u64,
    pub prompt_label: String,
    pub prompt_input: String,
    prompt_kind: Option<PromptKind>,
    prompt_epoch: u64,
    pub(crate) plugin_form: Option<plugins::PluginForm>,

    /// Independent lifecycle for log streams so opening logs doesn't tear down
    /// (and later reload) the underlying table/xray view. Tagged separately from
    /// the view `generation` so log lines can be invalidated on their own.
    log_gen: u64,
    log_flag: Arc<AtomicU64>,
    log_tasks: Vec<JoinHandle<()>>,
    /// Bumped when the machine wakes, so followed log streams reconnect.
    log_wake: tokio::sync::watch::Sender<u64>,
    event_gen: u64,
    event_task: Option<JoinHandle<()>>,
    /// The latest live events document and its title, kept whole so the
    /// faults filter can be toggled without waiting for the next update.
    events_doc: Vec<EventLine>,
    events_title: String,
    /// `Ctrl+Z` in the events view: show only events that are not `Normal`.
    events_faults_only: bool,

    pub pending: Option<Suspend>,
    /// Whether the platform has shell job control for the `suspend` action.
    pub job_control: bool,
    pub shell_target: Option<ShellTarget>,
    pub command_failure: Option<CommandFailure>,
    /// Mode to return to when leaving a transient view (logs/detail/diff).
    return_mode: Mode,
    /// Row key (ns/name) selected when a transient view was opened, restored on
    /// return so the cursor lands back on the same object.
    return_selection: Option<String>,
    filter_reselect: Option<FilterReselect>,
    pub should_quit: bool,
    matcher: crate::fuzzy::Fuzzy,
    rows_cache: RefCell<RowsCache>,
    /// Scratch buffer for the fuzzy filter's "namespace name" haystack, reused
    /// across rows so the filter pass doesn't allocate a `String` per object.
    hay_buf: RefCell<String>,

    /// Compiled log provider from `[providers.logs]`, re-resolved on context
    /// switch and `:reload` so each cluster can point at its own backend.
    pub log_provider: Option<crate::providers::LogProvider>,
    /// A `type = "gcp"` or `type = "link"` log provider: `L` opens the
    /// selection in a web log UI instead of the logs view.
    pub log_link: Option<crate::providers::LogLink>,
    /// Whether the resolved config has a `[providers.logs]` section, valid
    /// or not. Only an absent section lets `L` detect Cloud Logging on GKE.
    pub log_provider_configured: bool,
    /// Log UI links `L` built, in place of opening a browser.
    #[cfg(test)]
    pub(super) opened_links: Vec<String>,
    /// Queued OSC 52 clipboard escape sequence to emit from the main terminal loop.
    pub(super) pending_osc52: Option<String>,
    /// Prometheus/VictoriaMetrics backend for right-sizing (`:rightsize`),
    /// resolved to the API-server proxy on first use when autodiscovered.
    pub metrics_provider: Option<crate::providers::MetricsProvider>,
    /// Compiled custom views from config, re-resolved on context switch.
    pub user_views: HashMap<String, crate::views::View>,
    /// The named layout chosen per kind (by title) this session.
    layouts: HashMap<String, String>,
    /// Compiled warning/critical coloring thresholds from config, re-resolved
    /// on context switch and `:reload`.
    pub thresholds: crate::thresholds::Compiled,
    pub node_roles: Arc<crate::config::NodeRoles>,
    /// CRD printer-column fallbacks fetched per API resource for this cluster
    /// (`None` = fetched, nothing usable). Cleared on context switch.
    crd_views: HashMap<GroupVersionResource, Option<crate::views::View>>,
    server_table: crate::server_table::State,
    server_table_started: bool,
    /// Wide mode (`w`): show wide-only columns.
    pub wide: bool,
    /// Compact mode (`ctrl-e`): collapse the header to one line and hide the
    /// footer, so a tiled/multiplexed pane shows mostly table.
    pub compact: bool,
    /// Hide the header in normal and compact modes.
    pub hide_header: bool,
    pub terminal_title: bool,
    /// Background update checks are allowed (`update_check`). Off until
    /// startup reads the config, so tests never reach the network.
    pub update_check: bool,
    /// Raw `save_dir` setting for `ctrl-s` saves, resolved when a save runs.
    pub save_dir: Option<String>,
    /// The latest release the last update check found.
    pub latest_release: Option<crate::update::Release>,
    update_fetcher: UpdateFetcher,
    helm_runner: HelmRunner,
    /// Active column layout for the current view; rebuilt by
    /// [`App::refresh_view_spec`] whenever kind/views/wide change.
    spec: crate::columns::ViewSpec,
    /// The active view's `pin`, read with [`Self::spec`] so a frame does not
    /// look the view up again.
    pinned_columns: Option<Vec<String>>,
    /// Live preview split pane state for wide terminals (`:preview`).
    pub preview: preview::PreviewState,
    /// Last applied `[preview]` config, so session toggles survive reloads and
    /// context switches unless a layer changes the configured value.
    pub preview_cfg: crate::config::PreviewConfig,
}

impl App {
    pub fn new(cluster: Cluster, tx: Sender<Msg>) -> Self {
        let namespace = cluster.default_namespace.clone();
        let (pf_client, _) = tokio::sync::watch::channel(cluster.client.clone());
        Self {
            cluster,
            store: Store::default(),
            kind: None,
            kind_plural: String::new(),
            namespace,
            namespace_patterns: HashMap::new(),
            namespace_request: 0,
            namespace_errors: HashMap::new(),
            labels: None,
            fields: None,
            owner: None,
            rollout_managed: None,
            rollout_current_cache: std::cell::Cell::new(None),
            rollout_preview: 0,
            scope_label: None,
            generation: 0,
            gen_flag: Arc::new(AtomicU64::new(0)),
            resume_clock: None,
            resume_pending: None,
            credential_attempt: None,
            credential_attempts: 0,
            credential_rejected: false,
            credential_attempt_for_expiry: false,
            credential_retry_at: None,
            credential_error: None,
            context_switch_target: None,
            launch_namespace: None,
            tasks: Vec::new(),
            tx,
            state_writer: None,
            stack: Vec::new(),
            watch_key: None,
            view_cache: HashMap::new(),
            view_cache_order: VecDeque::new(),
            history: Vec::new(),
            history_pos: 0,
            mode: Mode::Table,
            table_state: TableState::default(),
            table_page_rows: 10,
            picker_page_items: 10,
            marked: HashSet::new(),
            mark_anchor: None,
            range_selection: None,
            sort_column: None,
            sort_origin: SortOrigin::Unset,
            sort_desc: false,
            col_offset: 0,
            col_scroll_max: 0,
            filter: String::new(),
            faults_only: false,
            workloads: None,
            ns_resources: ns_resources::State::default(),
            workload_focus: None,
            workload_skipped: 0,
            confirm_note: String::new(),
            filter_cache: RefCell::new(FilterCache {
                raw: String::new(),
                parsed: crate::filter::parse(""),
            }),
            highlight_cache: RefCell::new(HighlightCache::default()),
            header_cache: RefCell::new(None),
            picker_memos: RefCell::new(PickerMemos::default()),
            spec_rev: 0,
            spec_namespace: String::new(),
            applied_filter_labels: None,
            applied_filter_fields: None,
            pending_resource_query: None,
            #[cfg(test)]
            context_index_override: None,
            pending_argocd_target: None,
            argocd_return: None,
            pending_argocd_return: None,
            argocd_reselect: None,
            command: String::new(),
            cmd_suggestions: Vec::new(),
            cmd_sel: 0,
            cmd_navigated: false,
            flash: WELCOME_FLASH.into(),
            flash_err: false,
            watch_error_flash: None,
            // Pre-seeded so the first tick sees no change and leaves the
            // welcome hint's sticky flag alone.
            flash_seen: WELCOME_FLASH.into(),
            scrollbar_activity: None,
            flash_since: std::time::Instant::now(),
            flash_sticky: true,
            next_status_claim: 0,
            status_claim: None,
            last_action_error: None,
            detail: Scrollable::empty(),
            document_fullscreen: false,
            describe_source: None,
            native_describe: false,
            native_describe_override: false,
            refresh_task: None,
            managed_fields_task: None,
            document_reload_task: None,
            document_edit_task: None,
            document_edit_request: 0,
            yaml_edit: None,
            secret_edit: None,
            config_edit: false,
            reload_after_suspend: false,
            refresh_generation: 0,
            document_source: None,
            describe_task: None,
            cross_diff_request: 0,
            cross_diff_task: None,
            cross_diff_claim: None,
            #[cfg(test)]
            cross_diff_connector: None,
            explain_refresh_source: None,
            explain_task: None,
            help_filter: String::new(),
            help_cache: None,
            help_return: Mode::Table,
            help_scroll: 0,
            help_find_section: false,
            help_max_scroll: 0,
            help_viewport_h: 0,
            doc_filter_return: Mode::Detail,
            palette_return: Mode::Table,
            logs: LogsView::default(),
            ns_list: Vec::new(),
            ns_state: ListState::default(),
            namespace_favorites: Vec::new(),
            recent_namespaces: HashMap::new(),
            ns_filter: String::new(),
            ctx_list: Vec::new(),
            ctx_state: ListState::default(),
            ctx_filter: String::new(),
            ctx_reload: false,
            ctx_filtering: false,
            sort_picker_state: ListState::default(),
            sort_picker_filter: String::new(),
            copy_picker_state: ListState::default(),
            copy_picker_filter: String::new(),
            copy_picker_fields: Vec::new(),
            all_contexts: Vec::new(),
            user_aliases: HashMap::new(),
            plugins: Vec::new(),
            plugin_activity: None,
            plugin_task: None,
            plugin_run: 0,
            plugin_claim: None,
            bookmarks: Vec::new(),
            pending_bookmark: None,
            workspaces: Vec::new(),
            pending_workspace: None,
            active_workspace: None,
            guardrails: Vec::new(),
            debug: crate::config::DebugConfig::default(),
            launched_node_debuggers: Vec::new(),
            bundle_cfg: crate::config::BundleConfig::default(),
            logs_cfg: crate::config::LogsConfig::default(),
            fleet_cfg: crate::config::FleetConfig::default(),
            fleet_rows: Vec::new(),
            fleet_state: ListState::default(),
            fleet_marks: crate::fleet::FleetMarks::default(),
            fleet_marks_path: None,
            sort_memory: crate::sortmem::SortMemory::default(),
            remember_sort: true,
            mouse_scroll_lines: 3,
            mouse_enabled: false,
            sort_memory_path: None,
            namespace_memory: crate::nsmem::NamespaceMemory::default(),
            namespace_memory_path: None,
            find_items: Vec::new(),
            find_state: ListState::default(),
            find_query: String::new(),
            find_claim: None,
            pending_bundle: None,
            journal: crate::journal::Journal::default(),
            watch_errors: 0,
            watch_reconnects: 0,
            watch_polling: false,
            last_error: None,
            last_state_write_error: None,
            metrics_seen: false,
            metrics_error: None,
            rbac_allowed: None,
            last_rbac_ns: None,
            container_list: Vec::new(),
            container_state: ListState::default(),
            container_pod: None,
            container_resources: HashMap::new(),
            container_details: HashMap::new(),
            container_qos: String::new(),
            flux_menu_state: ListState::default(),
            transfer_menu_state: ListState::default(),
            transfer_target: None,
            transfers: Vec::new(),
            pvc: PvcExplore::default(),
            dir: dir::DirBrowser::default(),
            pvc_cfg: crate::config::PvcExploreConfig::default(),
            confirm_return: Mode::Table,
            auth_offered: None,
            port_forwards: Vec::new(),
            pf_client,
            pf_spawner: std::sync::Arc::new(default_pf_spawner),
            pf_port_binder: std::sync::Arc::new(default_port_binder),
            forwards_cfg: Vec::new(),
            pf_picker_items: Vec::new(),
            pf_picker_in_use: Vec::new(),
            pf_picker_state: ListState::default(),
            pf_picker_target: None,
            action_menu_targets: Vec::new(),
            action_menu_objects: Vec::new(),
            action_menu_kind: None,
            action_menu_return: Mode::Table,
            action_menu_selective: Vec::new(),
            notify_cfg: crate::config::NotifyConfig::default(),
            keymap: Keymap::default(),
            pf_state: ListState::default(),
            skin_list: crate::theme::BUILTIN_NAMES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            skin_state: ListState::default(),
            skin_preview_origin: None,
            snapshot_list: Vec::new(),
            snapshot_state: ListState::default(),
            skin_colors: HashMap::new(),
            config: crate::config::ConfigLoader::default(),
            session_skin: None,
            active_skin: None,
            config_warnings: Vec::new(),
            readonly: false,
            readonly_override: None,
            context_badge: None,
            ctx_badges: HashMap::new(),
            ctx_badge_request: 0,
            image_values: Vec::new(),
            image_target: None,
            metrics: HashMap::new(),
            container_metrics: HashMap::new(),
            container_history: metrics_history::ContainerHistory::default(),
            node_history: metrics_history::NodeHistory::default(),
            node_loads: None,
            pulse: Pulse::default(),
            xray_items: Vec::new(),
            xray_state: ListState::default(),
            explain_items: Vec::new(),
            explain_pods: Vec::new(),
            explain_state: ListState::default(),
            explain_selection_lost: false,
            explain_title: String::new(),
            findings_wrap: true,
            findings_scroll: FindingsScroll::default(),
            explain_source: None,
            explain_request: 0,
            ns_list_request: 0,
            ns_list_applied: 0,
            explain_claim: None,
            explain_return: Mode::Table,
            rbac: rbac::State::default(),
            adjacent_items: Vec::new(),
            adjacent_state: ListState::default(),
            adjacent_title: String::new(),
            adjacent_source: None,
            adjacent_request: 0,
            child_request: 0,
            child_task: None,
            child_status: String::new(),
            adjacent_warning: None,
            adjacent_claim: None,
            adjacent_return: Mode::Table,
            gitops_items: Vec::new(),
            gitops_state: ListState::default(),
            gitops_title: String::new(),
            gitops_source: None,
            gitops_source_kind: None,
            gitops_request: 0,
            gitops_claim: None,
            argocd_items: Vec::new(),
            argocd_state: ListState::default(),
            argocd_title: String::new(),
            argocd_source: None,
            argocd_source_kind: None,
            argocd_subject: None,
            argocd_destination: crate::argocd::Destination::Current,
            argocd_request: 0,
            argocd_claim: None,
            argocd_resources: Vec::new(),
            argocd_marked: HashSet::new(),
            argocd_expanded: HashMap::new(),
            argocd_children_request: 0,
            argocd_children_claims: Vec::new(),
            argocd_cause_claim: None,
            argocd_pending: false,
            argocd_following: false,
            argocd_gathered_at: None,
            argocd_causes: None,
            argocd_refresh_claims: HashSet::new(),
            timeline: crate::timeline::Timeline::default(),
            table_hit: RefCell::new(None),
            notify_tasks: HashMap::new(),
            notify_permits: Arc::new(tokio::sync::Semaphore::new(notify::NOTIFY_MAX_CONCURRENT)),
            pvc_helpers: Arc::new(std::sync::Mutex::new(Default::default())),
            notify_notes: HashMap::new(),
            notify_epoch: 0,
            context_epoch: 0,
            last_rediscovery: None,
            pending_rediscovery: None,
            rediscovery_request: 0,
            api_resources_request: 0,
            pending_notify: Vec::new(),
            prev_revisions: PrevRevisions::default(),
            timeline_target: None,
            timeline_state: ListState::default(),
            popup_scroll: 0,
            popup_max_scroll: 0,
            popup_viewport: 0,
            confirm_label: String::new(),
            drain: drain::DrainState::default(),
            confirm_action: None,
            confirm_epoch: 0,
            prompt_label: String::new(),
            prompt_input: String::new(),
            prompt_kind: None,
            prompt_epoch: 0,
            plugin_form: None,
            log_gen: 0,
            log_flag: Arc::new(AtomicU64::new(0)),
            log_tasks: Vec::new(),
            log_wake: tokio::sync::watch::channel(0).0,
            event_gen: 0,
            event_task: None,
            events_doc: Vec::new(),
            events_title: String::new(),
            events_faults_only: false,
            pending: None,
            job_control: cfg!(unix),
            shell_target: None,
            command_failure: None,
            return_mode: Mode::Table,
            return_selection: None,
            filter_reselect: None,
            should_quit: false,
            matcher: crate::fuzzy::Fuzzy::new(),
            hay_buf: RefCell::new(String::new()),
            rows_cache: RefCell::new(RowsCache {
                filter_second: 0,
                time_sensitive: false,
                dirty: true,
                rows_rev: 0,
                keys: Vec::new(),
                cells: crate::store::FastMap::default(),
                column_widths: None,
                dirty_width_keys: None,
                sort_keys: crate::store::FastMap::default(),
                helm_latest: None,
            }),
            log_provider: None,
            log_link: None,
            log_provider_configured: false,
            #[cfg(test)]
            opened_links: Vec::new(),
            pending_osc52: None,
            metrics_provider: None,
            user_views: HashMap::new(),
            layouts: HashMap::new(),
            thresholds: crate::thresholds::Compiled::default(),
            node_roles: Arc::new(crate::config::NodeRoles::default()),
            crd_views: HashMap::new(),
            server_table: crate::server_table::State::default(),
            server_table_started: false,
            wide: false,
            compact: false,
            hide_header: false,
            terminal_title: true,
            update_check: false,
            save_dir: None,
            latest_release: None,
            update_fetcher: default_update_fetcher,
            helm_runner: std::sync::Arc::new(|argv| Box::pin(actions::run_helm(argv))),
            spec: crate::columns::build_spec("", "", None, None, false),
            pinned_columns: None,
            preview: preview::PreviewState::default(),
            preview_cfg: crate::config::PreviewConfig::default(),
        }
    }

    fn arm_confirm(&mut self, action: ConfirmAction) {
        if let Some(ConfirmAction::PvcShell { .. }) = self.confirm_action.replace(action) {
            self.pvc_shell_cancelled();
        }
        self.confirm_note.clear();
        self.confirm_epoch = self.context_epoch;
    }

    fn arm_prompt(&mut self, kind: PromptKind) {
        if let Some(PromptKind::GuardConfirm { action, .. }) = self.prompt_kind.replace(kind)
            && matches!(*action, ConfirmAction::PvcShell { .. })
        {
            self.pvc_shell_cancelled();
        }
        self.prompt_epoch = self.context_epoch;
    }

    /// Tear down `Mode::Confirm` state, releasing any side-effects held by a
    /// pending `ConfirmAction` and clearing all confirm fields.
    ///
    /// Pass `reset_return = false` only when `Mode::Prompt` currently owns
    /// `confirm_return` (e.g. a guardrail prompt).
    fn clear_confirm_state(&mut self, reset_return: bool) -> Option<ConfirmAction> {
        let cancelled = self.confirm_action.take();
        if matches!(cancelled, Some(ConfirmAction::PvcShell { .. })) {
            self.pvc_shell_cancelled();
        }
        self.confirm_label.clear();
        self.confirm_note.clear();
        self.confirm_epoch = self.context_epoch;
        if reset_return {
            self.confirm_return = Mode::Table;
        }
        cancelled
    }

    /// Tear down `Mode::Prompt` state, releasing any side-effects held by a
    /// pending `PromptKind` and clearing all prompt fields.
    fn clear_prompt_state(&mut self, reset_return: bool) -> Option<PromptKind> {
        let cancelled = self.prompt_kind.take();
        if matches!(
            cancelled,
            Some(PromptKind::GuardConfirm { ref action, .. })
                if matches!(**action, ConfirmAction::PvcShell { .. })
        ) {
            self.pvc_shell_cancelled();
        }
        self.prompt_label.clear();
        self.prompt_input.clear();
        self.prompt_epoch = self.context_epoch;
        if reset_return {
            self.confirm_return = Mode::Table;
        }
        cancelled
    }

    /// Step down one layer of a stacked transient overlay (`Command` / `Help` /
    /// `DocFilter`), returning `None` once the bottom of those overlays is
    /// reached.
    fn overlay_parent(&self, mode: Mode) -> Option<Mode> {
        match mode {
            Mode::Command => Some(self.palette_return),
            Mode::Help => Some(self.help_return),
            Mode::DocFilter => Some(self.doc_filter_return),
            _ => None,
        }
    }

    /// Whether `target` is either the current mode or sits underneath stacked
    /// transient overlays (`Command`, `Help`, `DocFilter`) that return to it.
    fn mode_or_under_overlay(&self, target: Mode) -> bool {
        let mut mode = self.mode;
        for _ in 0..5 {
            if mode == target {
                return true;
            }
            let Some(parent) = self.overlay_parent(mode) else {
                break;
            };
            if parent == mode {
                break;
            }
            mode = parent;
        }
        false
    }

    /// Where an open `Mode::Prompt` returns to when dismissed or accepted.
    fn prompt_return(&self, include_pf_picker: bool) -> Mode {
        if include_pf_picker
            && matches!(
                self.prompt_kind,
                Some(PromptKind::PortForwardRemote { .. } | PromptKind::PortForwardLocal { .. })
            )
        {
            Mode::PortForwardPicker
        } else if self.prompt_over_logs() {
            Mode::Logs
        } else if self.prompt_over_contexts() {
            Mode::Contexts
        } else if self.prompt_over_pvc() {
            Mode::PvcExplore
        } else if self.over_dir_browser() {
            Mode::Dir
        } else if self.over_argocd_view() {
            Mode::Argocd
        } else if self.drain_confirmation() {
            Mode::Drain
        } else if self.prompt_over_document() {
            Mode::Detail
        } else {
            Mode::Table
        }
    }

    /// The host view underneath any active overlay(s). Used before a key event
    /// and during overlay teardown so returning from an overlay to its host
    /// does not look like leaving that view, while navigating away to another
    /// host cleanly runs teardown for the view left behind.
    fn overlay_host_mode(&self) -> Mode {
        let mut mode = self.mode;
        for _ in 0..6 {
            let next = match mode {
                Mode::Command => self.palette_return,
                Mode::Help => self.help_return,
                Mode::DocFilter => self.doc_filter_return,
                Mode::LogFilter => Mode::Logs,
                Mode::Confirm | Mode::PluginForm => self.overlay_return(),
                Mode::Prompt => self.prompt_return(true),
                Mode::Filter | Mode::SortPicker | Mode::CopyPicker => Mode::Table,
                other => return other,
            };
            if next == mode {
                return mode;
            }
            mode = next;
        }
        mode
    }

    /// Enforce overlay lifecycle invariants after any key or async message
    /// transition so `input.rs` and `lifecycle.rs` share a single source of
    /// truth and cannot diverge.
    fn reconcile_overlays(&mut self) {
        if self.should_quit || self.mode != Mode::Adjacent {
            self.cancel_children();
        }
        // Anything that navigated out of the PVC browser — a palette jump, a
        // bookmark, a workspace, an async view taking the screen — would
        // otherwise leave it holding a helper pod and two stale panes.
        // Transient overlays rooted at the browser (help, help search, palette,
        // transfer confirm/guardrail prompt) keep it alive.
        if self.pvc.active
            && self.mode != Mode::PvcExplore
            && (!self.mode.is_overlay() || self.overlay_host_mode() != Mode::PvcExplore)
        {
            self.leave_pvc_explore();
        }
        // A palette command that leaves the skin picker abandons its preview;
        // a palette or help visit that returns to the picker keeps it.
        if self.skin_preview_origin.is_some()
            && self.mode != Mode::Skins
            && (!self.mode.is_overlay() || self.overlay_host_mode() != Mode::Skins)
        {
            self.cancel_skin_preview();
        }
        // An apply preview lives only while its diff is on screen, or under
        // overlays that eventually return to it (help over the diff, then a
        // search over help).
        if self.dir.preview.is_some() && !self.mode_or_under_overlay(Mode::Diff) {
            self.dir.preview = None;
        }
        // Tear down orphaned Confirm / Prompt state once the dialog is neither
        // active nor sitting underneath a stacked transient overlay (`:`, `?`,
        // `/`). Only reset `confirm_return` when neither dialog owns it.
        let confirm_active = self.mode_or_under_overlay(Mode::Confirm);
        let prompt_active = self.mode_or_under_overlay(Mode::Prompt);
        if !confirm_active
            && (self.confirm_action.is_some()
                || !self.confirm_label.is_empty()
                || !self.confirm_note.is_empty()
                || (!prompt_active && self.confirm_return != Mode::Table))
        {
            self.clear_confirm_state(!prompt_active);
        }
        if !prompt_active
            && (self.prompt_kind.is_some()
                || !self.prompt_label.is_empty()
                || !self.prompt_input.is_empty())
        {
            self.clear_prompt_state(!confirm_active);
        }
        // A PVC shell waiting on a dialog can also be walked away from; if no
        // dialog or pending suspend still holds it, release the helper pod.
        let awaiting = confirm_active || prompt_active || self.pending.is_some();
        if self.pvc.shell_pending && !self.pvc.active && !awaiting {
            self.after_suspend();
        }
    }

    /// Discard modal mutation state that belongs to the previous context so an
    /// open dialog, prompt, or menu cannot execute against a different cluster
    /// or bypass the new context's read-only / guardrail settings.
    fn cancel_pending_modals(&mut self) {
        self.clear_confirm_state(true);
        self.clear_prompt_state(true);
        let had_cross_diff = self.cross_diff_task.is_some();
        self.cancel_cross_diff();
        if let Some(task) = self.document_edit_task.take() {
            task.abort();
        }
        self.yaml_edit = None;
        self.secret_edit = None;

        let had_dir_preview = self.dir.preview.take().is_some();

        self.action_menu_targets.clear();
        self.action_menu_objects.clear();
        self.action_menu_kind = None;
        self.action_menu_selective.clear();
        self.action_menu_return = Mode::Table;

        self.transfer_target = None;
        self.image_target = None;
        self.image_values.clear();
        self.container_pod = None;
        self.container_list.clear();
        self.pf_picker_target = None;
        self.pf_picker_items.clear();
        self.plugin_form = None;

        if let Some(cancel) = self.drain.cancel.take() {
            let _ = cancel.send(());
        }
        if !self.drain.targets.is_empty() || self.drain.started() || self.mode == Mode::Drain {
            self.drain = drain::DrainState::default();
        }

        let is_modal = |mode: Mode| {
            matches!(
                mode,
                Mode::Confirm
                    | Mode::Prompt
                    | Mode::FluxMenu
                    | Mode::TransferMenu
                    | Mode::Drain
                    | Mode::SetImage
                    | Mode::Containers
                    | Mode::Dir
                    | Mode::PortForwardPicker
                    | Mode::PluginForm
            )
        };
        if is_modal(self.mode) || ((had_dir_preview || had_cross_diff) && self.mode == Mode::Diff) {
            self.mode = Mode::Table;
        }
        if is_modal(self.palette_return) {
            self.palette_return = Mode::Table;
        }
        if is_modal(self.help_return) {
            self.help_return = Mode::Table;
        }
    }

    pub fn all_namespaces(&self) -> bool {
        self.namespace.is_empty()
    }

    /// Whether the active prompt was opened from the logs view, so the
    /// renderer keeps the logs (not the table) underneath it.
    pub fn prompt_over_logs(&self) -> bool {
        matches!(self.prompt_kind, Some(PromptKind::LogLookback))
    }

    /// Whether the active prompt was opened from the context switcher, so the
    /// renderer keeps the picker underneath it and esc/enter return there.
    pub fn prompt_over_contexts(&self) -> bool {
        matches!(self.prompt_kind, Some(PromptKind::RenameContext { .. }))
    }

    /// Where a confirm dialog returns to. Not every `Mode::Confirm` goes
    /// through `begin_guarded` (`:debug-clean` sets it directly), so a stale
    /// `confirm_return` must never send us to a browser that isn't open.
    pub(super) fn overlay_return(&self) -> Mode {
        if self.confirm_return == Mode::PvcExplore && self.pvc.active {
            Mode::PvcExplore
        } else if self.confirm_return == Mode::Contexts {
            Mode::Contexts
        } else if self.over_dir_browser() {
            Mode::Dir
        } else if self.over_argocd_view() {
            Mode::Argocd
        } else if self.drain_confirmation() {
            Mode::Drain
        } else if self.confirm_over_document() {
            Mode::Detail
        } else {
            Mode::Table
        }
    }

    /// Whether the open dialog belongs to the Argo CD view, so the renderer
    /// keeps the findings underneath it and closing returns there.
    pub fn over_argocd_view(&self) -> bool {
        let argocd_prune =
            |action: &ConfirmAction| matches!(action, ConfirmAction::ArgocdSyncPrune { .. });
        self.confirm_return == Mode::Argocd
            && self.argocd_source.is_some()
            && (self.confirm_action.as_ref().is_some_and(argocd_prune)
                || matches!(
                    &self.prompt_kind,
                    Some(PromptKind::GuardConfirm { action, .. }) if argocd_prune(action)
                ))
    }

    /// Whether the `t` action menu was opened from the Argo CD view.
    pub fn action_menu_over_argocd(&self) -> bool {
        self.action_menu_return == Mode::Argocd && self.argocd_source.is_some()
    }

    /// Whether `:argocd` is currently on screen, or sits underneath overlays
    /// (action menu, confirmation, help, palette) that return to it.
    pub(super) fn argocd_view_active(&self) -> bool {
        if self.argocd_source.is_none() {
            return false;
        }
        let mut mode = self.mode;
        for _ in 0..5 {
            mode = match mode {
                Mode::Argocd => return true,
                Mode::FluxMenu if self.action_menu_over_argocd() => Mode::Argocd,
                Mode::Confirm | Mode::Prompt if self.over_argocd_view() => Mode::Argocd,
                other => match self.overlay_parent(other) {
                    Some(parent) if parent != other => parent,
                    _ => break,
                },
            };
        }
        false
    }

    /// Whether the open dialog belongs to the manifest browser, so the
    /// renderer keeps the listing underneath it.
    pub fn over_dir_browser(&self) -> bool {
        let manifest = |action: &ConfirmAction| matches!(action, ConfirmAction::Manifest { .. });
        self.confirm_return == Mode::Dir
            && (self.confirm_action.as_ref().is_some_and(manifest)
                || matches!(
                    &self.prompt_kind,
                    Some(PromptKind::GuardConfirm { action, .. }) if manifest(action)
                ))
    }

    /// Whether the open dialog belongs to the PVC browser, so the renderer
    /// keeps the two panes underneath it.
    pub fn over_pvc_browser(&self) -> bool {
        self.pvc.active && self.confirm_return == Mode::PvcExplore
    }

    /// Whether the active prompt is a guardrail confirmation raised from the
    /// PVC browser, so esc/enter return to the browser instead of the table.
    pub(super) fn prompt_over_pvc(&self) -> bool {
        self.pvc.active
            && self.confirm_return == Mode::PvcExplore
            && matches!(self.prompt_kind, Some(PromptKind::GuardConfirm { .. }))
    }

    /// Whether the active prompt is a guardrail confirmation raised from a
    /// document view (the decoded Secret editor), so the document stays.
    pub fn prompt_over_document(&self) -> bool {
        self.confirm_return == Mode::Detail
            && self.document_source.is_some()
            && matches!(self.prompt_kind, Some(PromptKind::GuardConfirm { .. }))
    }

    /// Whether the logs view is showing the external log provider (enables
    /// provider-only keys like `T`).
    pub fn provider_logs_active(&self) -> bool {
        matches!(self.logs.source, Some(LogSource::Provider { .. }))
    }
}

mod actions;
mod command_failure;
pub use command_failure::{CommandFailure, ShellTarget};
mod adjacent;
mod argocd;
mod authz;
mod bookmarks;
mod bundle;
mod containers;
mod credentials;
mod dashboards;
mod details;
mod diagnostics;
pub mod dir;
mod drain;
mod explain;
mod find;
mod fleet;
mod gitops;
pub(crate) mod guardrails;
mod helpers;
mod input;
mod journal;
mod layouts;
mod lifecycle;
mod line_select;
mod log_follow;
pub use line_select::LineSelection;
mod logs;
pub use logs::{JsonView, RecordPart, RecordSpan};
mod metrics_history;
mod mouse;
mod mutations;
mod namespace_patterns;
pub use namespace_patterns::NamespacePatternAction;
pub mod api_resources;
mod config_edit;
mod navigation;
mod notify;
pub mod ns_resources;
mod overlays;
mod pickers;
mod plugins;
pub(crate) mod preview;
mod pvcexplore;
pub mod rbac;
mod rediscovery;
mod refresh;
mod resume;
mod rightsize;
mod rollout;
mod rows;
mod secret_edit;
mod snapshot;
mod timeline;
mod transfer;
mod update;
mod workloads;
mod workspaces;
mod yaml_edit;

use helpers::*;
pub use notify::notification_sequence;
pub use pickers::DEFAULT_SORT_LABEL;
pub use secret_edit::sweep_abandoned as sweep_abandoned_secret_edits;

#[cfg(test)]
mod tests;

/// Built-ins retain ownership of their command names when loading packages.
pub(crate) fn plugin_command_reserved(name: &str) -> bool {
    name == "plugin-cancel" || PALETTE_COMMANDS.iter().any(|c| c.names.contains(&name))
}

struct RangeSelection {
    anchor: usize,
    rows: Vec<(String, Option<String>)>,
    previous_marks: HashSet<String>,
}
