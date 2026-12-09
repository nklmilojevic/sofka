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
    EventLine, Msg, Pulse, RbacScope, ResourceUsage, RowKey, StatusClaim, Store, StoreMutation,
    WatchFailure, XrayItem, row_key,
};

pub use actions::{AppliedConfig, ConfigApplyMode};
pub use api_resources::SELECTOR_WARNING as API_RESOURCES_SELECTOR_WARNING;
pub(crate) use guardrails::ConfirmLevel;
pub use pvcexplore::{Pane, PvcExplore, PvcIntent};
#[cfg(test)]
pub(crate) use transfer::TransferAnchor;
pub(crate) use transfer::TransferProgress;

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

    pub fn take_osc52(&mut self) -> Option<String> {
        self.pending_osc52.take()
    }

    pub fn log_provider(&self) -> Option<&crate::providers::LogProvider> {
        self.log_backend.stream()
    }

    pub fn metrics_provider(&self) -> Option<&crate::providers::MetricsProvider> {
        self.metrics_backend.provider()
    }

    #[cfg(feature = "bench")]
    pub fn bench_invalidate_rows(&self) {
        self.invalidate_rows();
    }

    #[cfg(feature = "bench")]
    pub fn bench_refresh_view_spec(&mut self) {
        self.refresh_view_spec();
    }
}

const MAX_LOG_LINES_PAUSED: usize = 100_000;

const DOCUMENT_PAGE: usize = 20;

const LOG_BATCH_LINES: usize = 64;
const LOG_BATCH_MS: u64 = 50;

const WELCOME_FLASH: &str =
    "Welcome to sofka — ':' resource · enter drill · d describe · l logs · ? help";

const FLASH_TTL: std::time::Duration = std::time::Duration::from_secs(8);

const ARGOCD_GROUP: &str = "argoproj.io";

// The flux-operator CRD group (ResourceSet, ResourceSetInputProvider,
// FluxInstance). These kinds pause through an annotation, not `spec.suspend`.
const FLUX_OPERATOR_GROUP: &str = "fluxcd.controlplane.io";

const TOFU_CONTROLLER_GROUP: &str = "infra.contrib.fluxcd.io";

pub const FLUX_MENU_ITEMS: &[&str] = &["Suspend", "Resume", "Reconcile now", "Cancel"];

// The Flux menu for kinds whose controller honours `reconcile.fluxcd.io/forceAt`:
// HelmRelease, ResourceSetInputProvider, and FluxInstance.
pub const FLUX_FORCE_MENU_ITEMS: &[&str] = &[
    "Suspend",
    "Resume",
    "Reconcile now",
    "Force reconcile",
    "Cancel",
];

pub const CRONJOB_MENU_ITEMS: &[&str] = &["Trigger now", "Suspend", "Resume", "Cancel"];

pub const ARGOCD_MENU_ITEMS: &[&str] = &[
    "Suspend",
    "Resume",
    "Refresh",
    "Hard refresh",
    "Sync now",
    "Sync with prune",
    "Cancel",
];

// There is no "Sync now" — ApplicationSet has no `operation` field; it
// generates Applications on its own schedule, and syncing those individually
// is an Application-level action.
pub const ARGOCD_APPSET_MENU_ITEMS: &[&str] = &["Suspend", "Resume", "Cancel"];

pub const ARGOCD_SELECTIVE_MENU_ITEMS: &[&str] =
    &["Sync selected", "Sync selected with prune", "Cancel"];

pub const TRANSFER_MENU_ITEMS: &[&str] = &["Download from pod", "Upload to pod", "Cancel"];

#[derive(Debug)]
pub(super) struct ActiveStatusClaim {
    claim: StatusClaim,
    text: String,
    pending: bool,
}

const EXTERNAL_SECRET_KINDS: &[&str] = &["externalsecrets", "pushsecrets"];

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Mode {
    Table,
    Command,
    Filter,
    Detail,
    Logs,
    LogFilter,
    DocFilter,
    Help,
    Namespaces,
    Contexts,
    SortPicker,
    CopyPicker,
    Containers,
    SetImage,
    Drain,
    Confirm,
    Prompt,
    Pulse,
    Xray,
    Rbac,
    Explain,
    Timeline,
    Gitops,
    Argocd,
    Adjacent,
    Diff,
    Events,
    FluxMenu,
    TransferMenu,
    PortForwards,
    Skins,
    Snapshots,
    Fleet,
    Find,
    PvcExplore,
    Dir,
    PortForwardPicker,
    PluginForm,
}

impl Mode {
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

pub enum Suspend {
    Shell(Vec<String>),
    Recovery {
        argv: Vec<String>,
        failure: Box<CommandFailure>,
    },
    Authenticate {
        context: String,
        switch: bool,
    },
    Stop,
}

pub struct PortForward {
    pub(super) context: String,
    pub(super) cluster_url: String,
    pub(super) ns: String,
    pub(super) target: String,
    pub(super) parsed_target: Option<crate::k8s::portforward::ForwardTarget>,
    pub(super) ports: String,
    pub(super) config_name: Option<String>,
    pub(super) handle: crate::k8s::portforward::PortForwardHandle,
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

    pub fn binds_ipv4(&self) -> bool {
        self.handle.binds_ipv4()
    }

    pub fn stop(&mut self) {
        self.handle.stop();
    }
}

pub(super) struct PortForwardRequest {
    pub client: tokio::sync::watch::Receiver<kube::Client>,
    pub namespace: String,
    pub target: String,
    pub ports: String,
    pub on_state_change: Option<crate::k8s::portforward::StateNotify>,
}

type PortForwardSpawner = std::sync::Arc<
    dyn Fn(PortForwardRequest) -> std::io::Result<crate::k8s::portforward::PortForwardHandle>
        + Send
        + Sync,
>;

// Test-binds one local address before a port-forward starts. Overridable in
// tests: a port a test releases stays bound while a concurrently spawned
// child still holds its inherited copy of the socket.
type PortBinder =
    std::sync::Arc<dyn Fn(std::net::IpAddr, u16) -> std::io::Result<()> + Send + Sync>;

type UpdateFetcher = fn(
    bool,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<crate::update::Release, String>> + Send>,
>;

type HelmRunner = std::sync::Arc<
    dyn Fn(
            Vec<String>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Download,
    Upload,
}

impl TransferDirection {
    pub fn is_upload(self) -> bool {
        matches!(self, Self::Upload)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferPromptStep {
    Source,
    Dest { src: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchTarget {
    Resource {
        resource: Option<String>,
        namespace: Option<String>,
        filter: Option<String>,
    },
    Bookmark(Box<crate::config::Bookmark>),
}

impl Default for LaunchTarget {
    fn default() -> Self {
        Self::Resource {
            resource: None,
            namespace: None,
            filter: None,
        }
    }
}

impl LaunchTarget {
    pub(super) fn resolved_namespace(&self) -> Option<String> {
        match self {
            Self::Resource { namespace, .. } => namespace.clone(),
            Self::Bookmark(bm) => bm.namespace.as_deref().map(normalize_ns),
        }
    }

    pub fn from_namespace(namespace: Option<String>) -> Self {
        Self::Resource {
            resource: None,
            namespace,
            filter: None,
        }
    }
}

#[derive(Clone)]
pub(crate) enum PendingSwitchDestination {
    ResourceQuery(crate::filter::ResourceQuery),
    Bookmark(Box<crate::config::Bookmark>),
    Workspace(crate::config::Workspace),
    ArgocdTarget(Box<argocd::RemoteJump>),
    ArgocdReturn(Box<argocd::ArgocdReturn>),
}

enum ConfirmAction {
    Delete {
        kind: Kind,
        targets: Vec<(String, String)>,
        force: bool,
        cascade: Cascade,
        managed: Option<String>,
    },
    CsrDecision {
        kind: Kind,
        approve: bool,
        objs: Vec<DynamicObject>,
    },
    YamlEdit {
        kind: Kind,
        name: String,
        ns: String,
        object: Box<DynamicObject>,
        from_document: bool,
    },
    SecretEdit {
        kind: Kind,
        name: String,
        ns: String,
        patch: Value,
    },
    RolloutPause {
        kind: Kind,
        targets: Vec<(String, String)>,
        paused: bool,
    },
    Taint {
        kind: Kind,
        targets: Vec<String>,
        ops: Vec<mutations::TaintOp>,
    },
    MetadataPatch {
        kind: Kind,
        targets: Vec<(String, String)>,
        field: mutations::MetadataField,
        ops: Vec<mutations::MetadataOp>,
    },
    Exec {
        ns: String,
        name: String,
        container: Option<String>,
    },
    Attach {
        ns: String,
        name: String,
        container: Option<String>,
    },
    Transfer {
        ns: String,
        pod: String,
        container: Option<String>,
        direction: TransferDirection,
        src: String,
        dest: String,
    },
    Drain {
        targets: Vec<String>,
        options: drain::DrainOptions,
    },
    Restart {
        kind: Kind,
        targets: Vec<(String, String)>,
    },
    HelmRollback {
        ns: String,
        name: String,
        revision: String,
    },
    RolloutUndo {
        kind: Kind,
        workload: crate::rollout::Workload,
        name: String,
        uid: Option<String>,
        revision: i64,
        rev: Box<DynamicObject>,
    },
    ArgocdSyncPrune {
        kind: Kind,
        targets: Vec<(String, String)>,
        from_argocd: bool,
        resources: Vec<crate::argocd::ResourceRef>,
    },
    HelmUninstall {
        targets: Vec<(String, String)>,
    },
    Manifest {
        verb: dir::DirVerb,
        plan: dir::DirPlan,
    },
    NodeDebug {
        node: String,
        image: String,
        namespace: String,
        profile: Option<String>,
    },
    CleanupDebuggers,
    Debug {
        ns: String,
        pod: String,
        target: Option<String>,
        image: String,
        recovery: Option<Box<CommandFailure>>,
    },
    PvcHelper {
        ns: String,
        claim: String,
        intent: PvcIntent,
    },
    PvcShell {
        ns: String,
        pod: String,
        container: String,
        path: String,
        claim: String,
    },
    PvcClean {
        scope: Option<String>,
    },
    Authenticate {
        context: String,
        switch: bool,
    },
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
            ConfirmAction::Transfer { direction, .. } => direction.is_upload(),
            ConfirmAction::Plugin { mutating, .. } => *mutating,
            _ => true,
        }
    }
}

pub struct ActiveWorkspace {
    pub name: String,
    pub views: Vec<crate::config::WorkspaceView>,
    pub index: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginMode {
    Terminal,
    Popup,
    Report,
    Background,
}

#[derive(Clone, Debug)]
struct PodLogTarget {
    ns: String,
    name: String,
    uid: Option<String>,
    containers: Vec<String>,
}

#[derive(Clone, Debug)]
enum LogSource {
    Pods(Vec<PodLogTarget>),
    Pod {
        ns: String,
        name: String,
        uid: Option<String>,
        containers: Vec<String>,
        default: Option<String>,
        all_containers: bool,
    },
    Selector {
        ns: String,
        labels: String,
    },
    Single {
        ns: String,
        pod: String,
        container: Option<String>,
        previous: bool,
    },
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
    Debug {
        ns: String,
        pod: String,
        target: Option<String>,
        recovery: Option<Box<CommandFailure>>,
    },
    Transfer {
        ns: String,
        pod: String,
        container: Option<String>,
        direction: TransferDirection,
        step: TransferPromptStep,
    },
    LogLookback,
    GuardConfirm {
        expected: String,
        action: Box<ConfirmAction>,
    },
    RenameContext {
        old: String,
    },
    Taint {
        kind: Kind,
        targets: Vec<String>,
        managed: Option<String>,
    },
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
                | PromptKind::Transfer {
                    direction: TransferDirection::Upload,
                    ..
                }
                | PromptKind::Taint { .. }
                | PromptKind::MetadataPatch { .. }
        )
    }
}

#[derive(Default)]
pub struct FindingsScroll {
    pub heights: Vec<usize>,
    pub visible: usize,
    pub item: Option<(usize, String)>,
    pub skip: usize,
}

impl FindingsScroll {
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
    pub redact_header: bool,
    pub yaml: bool,
    pub lines: VecDeque<String>,
    pub scroll: usize,
    viewport: Option<DocumentViewport>,
    pub hscroll: usize,
    pub wrap: bool,
    pub filter: String,
    pub match_idx: usize,
    revision: u64,
    match_cache: RefCell<Option<MatchCache>>,
    selection: Option<LineSelection>,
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

#[derive(Clone)]
pub struct Suggestion {
    pub label: String,
    pub kind: SuggestKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SuggestKind {
    Command,
    Resource,
    Namespace,
    Context,
    Bookmark,
    Workspace,
    Layout,
    ConfigArg,
    PreviewArg,
}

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

    pub fn doc(title: String, lines: Vec<String>) -> Self {
        Scrollable {
            title,
            lines: lines.into(),
            ..Default::default()
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn drain_front(&mut self, n: usize) {
        self.lines.drain(0..n);
        self.revision = self.revision.wrapping_add(1);
        self.viewport = None;
    }

    pub fn clear_lines(&mut self) {
        self.lines.clear();
        self.revision = self.revision.wrapping_add(1);
        self.viewport = None;
    }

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

#[derive(Clone, Default)]
pub enum LogBackendState {
    #[default]
    Unconfigured,
    Invalid,
    Stream(Box<crate::providers::LogProvider>),
    Link(crate::providers::LogLink),
}

impl LogBackendState {
    pub fn stream(&self) -> Option<&crate::providers::LogProvider> {
        match self {
            Self::Stream(provider) => Some(provider),
            _ => None,
        }
    }
}

#[derive(Clone, Default)]
pub enum MetricsBackendState {
    #[default]
    Unconfigured,
    Invalid,
    Configured(Box<crate::providers::MetricsProvider>),
}

impl MetricsBackendState {
    pub fn provider(&self) -> Option<&crate::providers::MetricsProvider> {
        match self {
            Self::Configured(provider) => Some(provider),
            Self::Unconfigured | Self::Invalid => None,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLookback {
    Tail,
    Since(i64),
}

#[derive(Default)]
pub struct LogIndex {
    filter: String,
    wrap_width: Option<std::num::NonZeroUsize>,
    revision: u64,
    consumed: usize,
    shown: Vec<Option<u32>>,
    lines: Vec<u32>,
    consumed_markers: usize,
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

    pub fn line_at(&self, i: usize) -> Option<usize> {
        self.shown.get(i).copied().flatten().map(|x| x as usize)
    }

    pub fn start_row(&self, i: usize) -> usize {
        match i.checked_sub(1) {
            None => 0,
            Some(prev) => self.ends.get(prev).copied().unwrap_or(0) as usize,
        }
    }

    pub fn height_at(&self, i: usize) -> usize {
        self.ends.get(i).copied().unwrap_or(0) as usize - self.start_row(i)
    }

    pub fn first_at_row(&self, row: usize) -> usize {
        self.ends.partition_point(|&end| (end as usize) <= row)
    }

    fn reset(&mut self, filter: &str, wrap_width: Option<std::num::NonZeroUsize>, revision: u64) {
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

pub struct LogsView {
    pub view: Scrollable,
    line_meta: VecDeque<logs::LogLineMeta>,
    line_offset: usize,
    markers: VecDeque<usize>,
    pub follow: bool,
    pub filter: String,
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
    pub fullscreen: bool,
    pub since_anchor: Option<LogLookback>,
    pub viewport_rows: usize,
    pub viewport_h: usize,
    pub last_wrap_width: Option<std::num::NonZeroUsize>,
    pub max_hscroll: usize,
    source: Option<LogSource>,
    index: LogIndex,
    selection: Option<LineSelection>,
    selection_follow: bool,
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
            last_wrap_width: None,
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

    fn matches(&self, line: &str, meta: Option<&logs::LogLineMeta>) -> bool {
        self.matcher
            .matches_shown(line, meta.and_then(|meta| meta.display(self.json)))
            && (!self.warnings_only || Self::is_warning_or_error_line(self.json, line, meta))
    }

    pub fn index(&self) -> &LogIndex {
        &self.index
    }

    pub fn refresh_index(&mut self, wrap_width: Option<std::num::NonZeroUsize>) -> &LogIndex {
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

    pub fn anchor_label(&self) -> Option<String> {
        let secs = match self.since_anchor? {
            LogLookback::Tail => return Some("tail".into()),
            LogLookback::Since(secs) => secs,
        };
        for (unit, scale) in [("d", 86_400), ("h", 3600), ("m", 60), ("s", 1)] {
            if secs % scale == 0 {
                return Some(format!("{}{unit}", secs / scale));
            }
        }
        None
    }
}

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

const PREV_REVISIONS_MAX: usize = 256;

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

struct FilterReselect {
    generation: u64,
    key: String,
    index: usize,
}

struct FilterCache {
    raw: String,
    parsed: crate::filter::Structured,
}

#[derive(Default)]
struct HighlightCache {
    filter: String,
    rows: crate::store::FastMap<Box<str>, Option<Rc<[usize]>>>,
}

struct HeaderCache {
    namespace: bool,
    spec_rev: u64,
    headers: Rc<[String]>,
}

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
    headers: Rc<[String]>,
    value: Rc<Vec<String>>,
}

struct CopyEntryMemo {
    filter: String,
    fields: Vec<(String, String)>,
    value: Rc<Vec<(String, String)>>,
}

const HIGHLIGHT_CACHE_LIMIT: usize = 4096;

#[derive(Default)]
struct RowsCache {
    filter_second: i64,
    time_sensitive: bool,
    dirty: bool,
    rows_rev: u64,
    keys: Vec<RowKey>,
    cells: crate::store::FastMap<RowKey, CellCacheEntry>,
    column_widths: Option<TableWidthCache>,
    dirty_width_keys: Option<Vec<String>>,
    sort_keys: crate::store::FastMap<RowKey, SortKeyEntry>,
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
    rollout_current: Option<i64>,
    cell_masks: Vec<u64>,
    row_mask: u64,
}

fn subseq_mask(s: &str) -> u64 {
    if !s.is_ascii() {
        return u64::MAX;
    }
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

const HISTORY_MAX: usize = 50;

const VIEW_CACHE_MAX: usize = 8;

const VIEW_CACHE_MAX_OBJECTS: usize = 10_000;

#[derive(Clone, PartialEq, Eq, Hash)]
struct ViewKey {
    resource: GroupVersionResource,
    kind_plural: String,
    namespace: String,
    namespaces: Vec<String>,
    labels: Option<String>,
    fields: Option<String>,
}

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
    pub namespace: String,
    namespace_patterns: HashMap<String, Vec<String>>,
    namespace_request: u64,
    namespace_errors: HashMap<String, (String, WatchFailure)>,
    pub labels: Option<String>,
    pub fields: Option<String>,
    pub owner: Option<OwnerScope>,
    rollout_managed: Option<String>,
    rollout_current_cache: std::cell::Cell<Option<(u64, u64, Option<i64>)>>,
    rollout_preview: u64,
    pub scope_label: Option<String>,

    pub generation: u64,
    gen_flag: Arc<AtomicU64>,
    resume_clock: Option<resume::Clock>,
    resume_pending: Option<&'static str>,
    credential_attempt: Option<u64>,
    credential_attempts: u64,
    credential_rejected: bool,
    credential_attempt_for_expiry: bool,
    credential_retry_at: Option<std::time::Instant>,
    credential_error: Option<String>,
    context_switch_target: Option<(u64, String)>,
    pending_launch: Option<LaunchTarget>,
    pub tasks: Vec<JoinHandle<()>>,
    pub tx: Sender<Msg>,
    pub state_writer: Option<crate::state_writer::StateWriter>,
    stack: Vec<Frame>,
    watch_key: Option<ViewKey>,
    view_cache: HashMap<ViewKey, crate::store::Items>,
    view_cache_order: VecDeque<ViewKey>,
    history: Vec<ViewEntry>,
    history_pos: usize,

    pub mode: Mode,
    pub table_state: TableState,
    pub table_page_rows: usize,
    pub picker_page_items: usize,
    pub marked: HashSet<String>,
    mark_anchor: Option<String>,
    range_selection: Option<RangeSelection>,
    pub sort_column: Option<usize>,
    sort_origin: SortOrigin,
    pub sort_desc: bool,
    pub col_offset: usize,
    pub col_scroll_max: usize,
    pub filter: String,
    pub faults_only: bool,
    workloads: Option<workloads::WorkloadsView>,
    ns_resources: ns_resources::State,
    workload_focus: Option<Kind>,
    workload_skipped: usize,
    confirm_note: String,
    filter_cache: RefCell<FilterCache>,
    highlight_cache: RefCell<HighlightCache>,
    header_cache: RefCell<Option<HeaderCache>>,
    picker_memos: RefCell<PickerMemos>,
    spec_rev: u64,
    spec_namespace: String,
    applied_filter_labels: Option<String>,
    applied_filter_fields: Option<String>,
    pub(crate) pending_switch: Option<PendingSwitchDestination>,
    #[cfg(test)]
    pub(super) context_index_override: Option<crate::k8s::ContextIndex>,
    argocd_return: Option<argocd::ArgocdReturn>,
    argocd_reselect: Option<usize>,
    pub command: String,
    pub cmd_suggestions: Vec<Suggestion>,
    pub cmd_sel: usize,
    cmd_navigated: bool,
    pub scrollbar_activity: Option<std::time::Instant>,
    pub flash: String,
    pub flash_err: bool,
    pub(super) watch_error_flash: Option<String>,
    pub(super) flash_seen: String,
    pub(super) flash_since: std::time::Instant,
    pub(super) flash_sticky: bool,
    pub(super) next_status_claim: u64,
    pub(super) status_claim: Option<ActiveStatusClaim>,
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
    pub help_filter: String,
    pub(crate) help_cache: Option<crate::ui::HelpCache>,
    pub help_return: Mode,
    pub help_scroll: u16,
    pub help_find_section: bool,
    pub help_max_scroll: u16,
    pub help_viewport_h: u16,
    pub doc_filter_return: Mode,
    pub palette_return: Mode,
    pub logs: LogsView,

    pub ns_list: Vec<String>,
    pub ns_state: ListState,
    pub namespace_favorites: Vec<String>,
    pub recent_namespaces: HashMap<String, VecDeque<String>>,
    pub ns_filter: String,

    pub ctx_list: Vec<String>,
    pub ctx_state: ListState,
    pub ctx_filter: String,
    pub(crate) ctx_reload: bool,
    pub ctx_filtering: bool,
    pub sort_picker_state: ListState,
    pub sort_picker_filter: String,
    pub copy_picker_state: ListState,
    pub copy_picker_filter: String,
    pub copy_picker_fields: Vec<(String, String)>,
    pub all_contexts: Vec<String>,
    pub user_aliases: HashMap<String, String>,
    pub plugins: Vec<crate::config::Plugin>,
    pub(crate) plugin_activity: Option<plugins::PluginActivity>,
    pub(super) plugin_task: Option<crate::plugins::Task>,
    pub(super) plugin_run: u64,
    pub(super) plugin_claim: Option<StatusClaim>,
    pub bookmarks: Vec<crate::config::Bookmark>,
    pub workspaces: Vec<crate::config::Workspace>,
    pub guardrails: Vec<crate::config::Guardrail>,
    pub debug: crate::config::DebugConfig,
    pub launched_node_debuggers: Vec<LaunchedNodeDebugger>,
    pub bundle_cfg: crate::config::BundleConfig,
    pub logs_cfg: crate::config::LogsConfig,
    pub fleet_cfg: crate::config::FleetConfig,
    pub fleet_rows: Vec<crate::fleet::FleetRow>,
    pub fleet_state: ListState,
    pub fleet_marks: crate::fleet::FleetMarks,
    pub fleet_marks_path: Option<std::path::PathBuf>,
    pub sort_memory: crate::sortmem::SortMemory,
    pub remember_sort: bool,
    pub mouse_scroll_lines: u16,
    pub mouse_enabled: bool,
    pub sort_memory_path: Option<std::path::PathBuf>,
    pub namespace_memory: crate::nsmem::NamespaceMemory,
    pub namespace_memory_path: Option<std::path::PathBuf>,
    pub find_items: Vec<crate::store::FindItem>,
    pub find_state: ListState,
    pub find_query: String,
    find_claim: Option<StatusClaim>,
    pub pending_bundle: Option<(String, String)>,
    pub journal: crate::journal::Journal,
    pub watch_errors: u64,
    pub watch_reconnects: u64,
    pub watch_polling: bool,
    pub last_error: Option<String>,
    pub last_state_write_error: Option<String>,
    pub metrics_seen: bool,
    pub metrics_error: Option<String>,
    pub active_workspace: Option<ActiveWorkspace>,
    rbac_allowed: Option<HashSet<String>>,
    last_rbac_ns: Option<String>,

    pub container_list: Vec<String>,
    pub container_state: ListState,
    container_pod: Option<(String, String)>,
    pub container_resources: HashMap<String, crate::columns::ContainerResources>,
    pub(crate) container_details: HashMap<String, containers::ContainerDetails>,
    pub container_qos: String,

    pub flux_menu_state: ListState,

    pub transfer_menu_state: ListState,
    pub transfer_target: Option<(String, String, Option<String>)>,

    pub(crate) transfers: Vec<TransferProgress>,

    pub pvc: PvcExplore,
    pub dir: dir::DirBrowser,
    pub pvc_cfg: crate::config::PvcExploreConfig,

    pub(super) confirm_return: Mode,
    auth_offered: Option<u64>,

    pub port_forwards: Vec<PortForward>,
    pub(super) pf_client: tokio::sync::watch::Sender<kube::Client>,
    pf_spawner: PortForwardSpawner,
    pf_port_binder: PortBinder,
    pub pf_state: ListState,
    pub pf_picker_items: Vec<String>,
    pub pf_picker_in_use: Vec<bool>,
    pub pf_picker_state: ListState,
    pub(super) pf_picker_target: Option<(String, String)>,
    pub(super) action_menu_targets: Vec<(String, String)>,
    pub(super) action_menu_objects: Vec<DynamicObject>,
    pub(super) action_menu_kind: Option<Kind>,
    pub(super) action_menu_return: Mode,
    pub(super) action_menu_selective: Vec<crate::argocd::ResourceRef>,
    pub forwards_cfg: Vec<crate::config::Forward>,
    pub notify_cfg: crate::config::NotifyConfig,
    pub keymap: Keymap,

    pub skin_list: Vec<String>,
    pub skin_state: ListState,
    pub skin_preview_origin: Option<(Option<String>, crate::theme::Palette)>,
    pub snapshot_list: Vec<(std::path::PathBuf, String)>,
    pub snapshot_state: ListState,
    pub skin_colors: HashMap<String, String>,
    pub config: crate::config::ConfigLoader,
    pub session_skin: Option<String>,
    pub active_skin: Option<String>,
    pub config_warnings: Vec<String>,
    pub readonly: bool,
    pub readonly_override: Option<bool>,
    pub context_badge: Option<crate::config::ContextBadge>,
    pub ctx_badges: HashMap<String, crate::config::ContextBadge>,
    pub(crate) ctx_badge_request: u64,

    pub image_values: Vec<String>,
    image_target: Option<(String, String, String)>,

    pub metrics: HashMap<String, (i64, i64)>,
    pub container_metrics: HashMap<String, (i64, i64)>,
    pub(crate) container_history: metrics_history::ContainerHistory,
    pub(crate) node_history: metrics_history::NodeHistory,
    pub node_loads: Option<HashMap<String, crate::columns::NodeLoad>>,

    pub pulse: Pulse,
    pub xray_items: Vec<XrayItem>,
    pub xray_state: ListState,
    pub explain_items: Vec<crate::explain::Finding>,
    explain_pods: Vec<DynamicObject>,
    pub explain_state: ListState,
    explain_selection_lost: bool,
    pub explain_title: String,
    pub findings_wrap: bool,
    pub findings_scroll: FindingsScroll,
    pub explain_source: Option<DynamicObject>,
    explain_request: u64,
    ns_list_request: u64,
    ns_list_applied: u64,
    explain_claim: Option<StatusClaim>,
    explain_return: Mode,
    pub rbac: rbac::State,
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
    adjacent_return: Mode,
    pub gitops_items: Vec<crate::explain::Finding>,
    pub gitops_state: ListState,
    pub gitops_title: String,
    pub gitops_source: Option<DynamicObject>,
    gitops_source_kind: Option<Kind>,
    gitops_request: u64,
    gitops_claim: Option<StatusClaim>,
    pub argocd_items: Vec<crate::explain::Finding>,
    pub argocd_state: ListState,
    pub argocd_title: String,
    pub argocd_source: Option<DynamicObject>,
    argocd_source_kind: Option<Kind>,
    pub argocd_subject: Option<crate::argocd::ArgocdSubject>,
    pub argocd_destination: crate::argocd::Destination,
    argocd_request: u64,
    argocd_claim: Option<StatusClaim>,
    pub argocd_resources: Vec<crate::argocd::ManagedResource>,
    pub argocd_marked: HashSet<crate::argocd::ResourceRef>,
    argocd_expanded: HashMap<usize, u64>,
    argocd_children_request: u64,
    argocd_children_claims: Vec<StatusClaim>,
    argocd_cause_claim: Option<StatusClaim>,
    argocd_pending: bool,
    argocd_following: bool,
    argocd_gathered_at: Option<std::time::Instant>,
    argocd_causes: Option<Vec<crate::explain::Finding>>,
    argocd_refresh_claims: HashSet<StatusClaim>,
    pub timeline: crate::timeline::Timeline,
    pub(super) table_hit: RefCell<Option<mouse::TableHit>>,
    pub(super) notify_tasks: HashMap<String, tokio::task::JoinHandle<()>>,
    pub(super) notify_permits: Arc<tokio::sync::Semaphore>,
    pvc_helpers: pvcexplore::PvcHelperRegistry,
    pub(super) notify_notes: HashMap<String, String>,
    pub(super) notify_epoch: u64,
    pub(super) context_epoch: u64,
    pub(super) last_rediscovery: Option<std::time::Instant>,
    pending_rediscovery: Option<(u64, rediscovery::Retry)>,
    pub(super) rediscovery_request: u64,
    pub(super) api_resources_request: u64,
    pub(super) pending_notify: Vec<String>,
    pub(super) prev_revisions: PrevRevisions,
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

    log_gen: u64,
    log_flag: Arc<AtomicU64>,
    log_tasks: Vec<JoinHandle<()>>,
    log_wake: tokio::sync::watch::Sender<u64>,
    event_gen: u64,
    event_task: Option<JoinHandle<()>>,
    events_doc: Vec<EventLine>,
    events_title: String,
    events_faults_only: bool,

    pub pending: Option<Suspend>,
    pub job_control: bool,
    pub shell_target: Option<ShellTarget>,
    pub command_failure: Option<CommandFailure>,
    return_mode: Mode,
    return_selection: Option<String>,
    filter_reselect: Option<FilterReselect>,
    filter_edit_anchor: Option<String>,
    pub should_quit: bool,
    matcher: crate::fuzzy::Fuzzy,
    rows_cache: RefCell<RowsCache>,
    hay_buf: RefCell<String>,

    pub log_backend: LogBackendState,
    #[cfg(test)]
    pub(super) opened_links: Vec<String>,
    pub(super) pending_osc52: Option<String>,
    pub metrics_backend: MetricsBackendState,
    pub user_views: HashMap<String, crate::views::View>,
    layouts: HashMap<String, String>,
    pub thresholds: crate::thresholds::Compiled,
    pub node_roles: Arc<crate::config::NodeRoles>,
    crd_views: HashMap<GroupVersionResource, Option<crate::views::View>>,
    server_table: crate::server_table::State,
    server_table_started: bool,
    pub wide: bool,
    pub compact: bool,
    pub hide_header: bool,
    pub terminal_title: bool,
    pub update_check: bool,
    pub save_dir: Option<String>,
    pub latest_release: Option<crate::update::Release>,
    update_fetcher: UpdateFetcher,
    helm_runner: HelmRunner,
    spec: crate::columns::ViewSpec,
    pinned_columns: Option<Vec<String>>,
    pub preview: preview::PreviewState,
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
            pending_launch: None,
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
            pending_switch: None,
            #[cfg(test)]
            context_index_override: None,
            argocd_return: None,
            argocd_reselect: None,
            command: String::new(),
            cmd_suggestions: Vec::new(),
            cmd_sel: 0,
            cmd_navigated: false,
            flash: WELCOME_FLASH.into(),
            flash_err: false,
            watch_error_flash: None,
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
            workspaces: Vec::new(),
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
            filter_edit_anchor: None,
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
            log_backend: LogBackendState::default(),
            #[cfg(test)]
            opened_links: Vec::new(),
            pending_osc52: None,
            metrics_backend: MetricsBackendState::default(),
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

    fn cancel_confirm_action(&mut self, action: &ConfirmAction) {
        if matches!(action, ConfirmAction::PvcShell { .. }) {
            self.pvc_shell_cancelled();
        }
    }

    fn arm_confirm(&mut self, action: ConfirmAction) {
        if let Some(prev) = self.confirm_action.replace(action) {
            self.cancel_confirm_action(&prev);
        }
        self.confirm_note.clear();
        self.confirm_epoch = self.context_epoch;
    }

    fn arm_prompt(&mut self, kind: PromptKind) {
        if let Some(PromptKind::GuardConfirm { action, .. }) = self.prompt_kind.replace(kind) {
            self.cancel_confirm_action(&action);
        }
        self.prompt_epoch = self.context_epoch;
    }

    fn clear_confirm_state(&mut self, reset_return: bool) -> Option<ConfirmAction> {
        let cancelled = self.confirm_action.take();
        if let Some(action) = &cancelled {
            self.cancel_confirm_action(action);
        }
        self.confirm_label.clear();
        self.confirm_note.clear();
        self.confirm_epoch = self.context_epoch;
        if reset_return {
            self.confirm_return = Mode::Table;
        }
        cancelled
    }

    fn clear_prompt_state(&mut self, reset_return: bool) -> Option<PromptKind> {
        let cancelled = self.prompt_kind.take();
        if let Some(PromptKind::GuardConfirm { action, .. }) = &cancelled {
            self.cancel_confirm_action(action);
        }
        self.prompt_label.clear();
        self.prompt_input.clear();
        self.prompt_epoch = self.context_epoch;
        if reset_return {
            self.confirm_return = Mode::Table;
        }
        cancelled
    }

    fn overlay_parent(&self, mode: Mode) -> Option<Mode> {
        match mode {
            Mode::Command => Some(self.palette_return),
            Mode::Help => Some(self.help_return),
            Mode::DocFilter => Some(self.doc_filter_return),
            _ => None,
        }
    }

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

    fn reconcile_overlays(&mut self) {
        if self.mode != Mode::Filter {
            self.filter_edit_anchor = None;
        }
        if self.should_quit || self.mode != Mode::Adjacent {
            self.cancel_children();
        }
        if self.pvc.active
            && self.mode != Mode::PvcExplore
            && (!self.mode.is_overlay() || self.overlay_host_mode() != Mode::PvcExplore)
        {
            self.leave_pvc_explore();
        }
        if self.skin_preview_origin.is_some()
            && self.mode != Mode::Skins
            && (!self.mode.is_overlay() || self.overlay_host_mode() != Mode::Skins)
        {
            self.cancel_skin_preview();
        }
        if self.dir.preview.is_some() && !self.mode_or_under_overlay(Mode::Diff) {
            self.dir.preview = None;
        }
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
        let awaiting = confirm_active || prompt_active || self.pending.is_some();
        if self.pvc.shell_pending && !self.pvc.active && !awaiting {
            self.after_suspend();
        }
    }

    fn cancel_pending_modals(&mut self) {
        self.clear_confirm_state(true);
        self.clear_prompt_state(true);
        self.filter_edit_anchor = None;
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

    pub fn prompt_over_logs(&self) -> bool {
        matches!(self.prompt_kind, Some(PromptKind::LogLookback))
    }

    pub fn prompt_over_contexts(&self) -> bool {
        matches!(self.prompt_kind, Some(PromptKind::RenameContext { .. }))
    }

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

    pub fn action_menu_over_argocd(&self) -> bool {
        self.action_menu_return == Mode::Argocd && self.argocd_source.is_some()
    }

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

    pub fn over_dir_browser(&self) -> bool {
        let manifest = |action: &ConfirmAction| matches!(action, ConfirmAction::Manifest { .. });
        self.confirm_return == Mode::Dir
            && (self.confirm_action.as_ref().is_some_and(manifest)
                || matches!(
                    &self.prompt_kind,
                    Some(PromptKind::GuardConfirm { action, .. }) if manifest(action)
                ))
    }

    pub fn over_pvc_browser(&self) -> bool {
        self.pvc.active && self.confirm_return == Mode::PvcExplore
    }

    pub(super) fn prompt_over_pvc(&self) -> bool {
        self.pvc.active
            && self.confirm_return == Mode::PvcExplore
            && matches!(self.prompt_kind, Some(PromptKind::GuardConfirm { .. }))
    }

    pub fn prompt_over_document(&self) -> bool {
        self.confirm_return == Mode::Detail
            && self.document_source.is_some()
            && matches!(self.prompt_kind, Some(PromptKind::GuardConfirm { .. }))
    }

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
pub use line_select::{LineMark, LineSelection};
mod logs;
pub use logs::{JsonView, RecordPart, RecordSpan};
mod metrics_history;
mod mouse;
pub use mouse::ColumnHit;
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

pub(crate) fn plugin_command_reserved(name: &str) -> bool {
    name == "plugin-cancel" || PALETTE_COMMANDS.iter().any(|c| c.names.contains(&name))
}

struct RangeSelection {
    anchor: usize,
    rows: Vec<(String, Option<String>)>,
    previous_marks: HashSet<String>,
}
