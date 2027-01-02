use crate::{config::KeysConfig, keys::KeyChord};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::BTreeMap;
use std::sync::OnceLock;

macro_rules! actions {
    ($($variant:ident => ($name:literal, $description:literal)),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        pub enum Action { $($variant),* }
        impl Action {
            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $name),* }
            }
            pub fn description(self) -> &'static str {
                match self { $(Self::$variant => $description),* }
            }
        }
    };
}

actions! {
    Accept => ("accept", "accept selection or input"),
    ActionMenu => ("action_menu", "resource action menu"),
    Adjacent => ("adjacent", "adjacent"),
    AllContainers => ("all_containers", "toggle default and all containers"),
    AllNamespaces => ("all_namespaces", "all namespaces"),
    ApiResources => ("api_resources", "browse discovered API resources"),
    Anchor0 => ("anchor_0", "tail logs"),
    Anchor1 => ("anchor_1", "logs from last minute"),
    Anchor2 => ("anchor_2", "logs from last 5 minutes"),
    Anchor3 => ("anchor_3", "logs from last 15 minutes"),
    Anchor4 => ("anchor_4", "logs from last 30 minutes"),
    Anchor5 => ("anchor_5", "logs from last hour"),
    Annotate => ("annotate", "annotate resources"),
    Apply => ("apply", "apply"),
    Approve => ("approve", "approve"),
    Attach => ("attach", "attach"),
    AutoRefresh => ("auto_refresh", "toggle automatic refresh"),
    ResetBaseline => ("reset_baseline", "reset diff baseline to displayed resource"),
    Back => ("back", "back or clear search"),
    Backspace => ("backspace", "backspace"),
    Cascade => ("cascade", "cascade"),
    Clear => ("clear", "clear"),
    ClearLine => ("clear_line", "clear line"),
    Close => ("close", "close view"),
    Command => ("command", "command palette"),
    Compact => ("compact", "toggle compact mode"),
    Contexts => ("contexts", "context switcher"),
    Complete => ("complete", "fill the highlighted suggestion"),
    Copy => ("copy", "copy"),
    CopyCell => ("copy_cell", "copy cell"),
    CopyLines => ("copy_lines", "copy the selected lines"),
    CopyName => ("copy_name", "copy name"),
    Cordon => ("cordon", "cordon"),
    Debug => ("debug", "debug"),
    DecodeSecret => ("decode_secret", "decode secret"),
    Delete => ("delete", "delete"),
    Deny => ("deny", "deny"),
    DeleteWord => ("delete_word", "delete word"),
    Describe => ("describe", "describe"),
    DiscoverChildren => ("discover_children", "discover children"),
    Down => ("down", "down"),
    Drain => ("drain", "drain"),
    Edit => ("edit", "edit"),
    Events => ("events", "events"),
    Exit => ("exit", "quit from table"),
    Explain => ("explain", "explain"),
    Faults => ("faults", "faults"),
    ToggleOwned => ("toggle_owned", "show owned pods and jobs in workloads"),
    FavoriteNamespace1 => ("favorite_namespace_1", "select configured favourite namespace 1"),
    FavoriteNamespace2 => ("favorite_namespace_2", "select configured favourite namespace 2"),
    FavoriteNamespace3 => ("favorite_namespace_3", "select configured favourite namespace 3"),
    FavoriteNamespace4 => ("favorite_namespace_4", "select configured favourite namespace 4"),
    FavoriteNamespace5 => ("favorite_namespace_5", "select configured favourite namespace 5"),
    FavoriteNamespace6 => ("favorite_namespace_6", "select configured favourite namespace 6"),
    FavoriteNamespace7 => ("favorite_namespace_7", "select configured favourite namespace 7"),
    FavoriteNamespace8 => ("favorite_namespace_8", "select configured favourite namespace 8"),
    FavoriteNamespace9 => ("favorite_namespace_9", "select configured favourite namespace 9"),
    Filter => ("filter", "filter"),
    First => ("first", "first row"),
    FleetMark => ("fleet_mark", "fleet mark"),
    Follow => ("follow", "follow"),
    Force => ("force", "force"),
    ForceDelete => ("force_delete", "force delete"),
    Fullscreen => ("fullscreen", "fullscreen"),
    HalfPageDown => ("half_page_down", "half page down"),
    HalfPageUp => ("half_page_up", "half page up"),
    Help => ("help", "help"),
    HistoryBack => ("history_back", "history back"),
    HistoryForward => ("history_forward", "history forward"),
    Inspect => ("inspect", "decode secret or browse PVC"),
    InvertSort => ("invert_sort", "invert sort"),
    Label => ("label", "label resources"),
    Last => ("last", "last row"),
    Left => ("left", "left"),
    Logs => ("logs", "logs"),
    LogWarnings => ("log_warnings", "toggle warning and error logs"),
    LogMarker => ("log_marker", "add visual log marker"),
    Lookback => ("lookback", "lookback"),
    ManagedFields => ("managed_fields", "show or hide managedFields in YAML"),
    Mark => ("mark", "mark"),
    MarkRange => ("mark_range", "mark rows from the last mark to the cursor"),
    RangeDown => ("range_down", "extend or reduce selection down"),
    RangeUp => ("range_up", "extend or reduce selection up"),
    Namespaces => ("namespaces", "namespaces"),
    NsResources => ("ns_resources", "kinds with objects in the namespace"),
    NamespaceSelected => ("namespace_selected", "selected resource namespace"),
    NextMatch => ("next_match", "next match"),
    NextSection => ("next_section", "jump to the next section"),
    NextView => ("next_view", "next view"),
    Node => ("node", "node"),
    Open => ("open", "open selection"),
    Owner => ("owner", "owner"),
    PageDown => ("page_down", "page down"),
    PageUp => ("page_up", "page up"),
    Parent => ("parent", "parent"),
    PluginActivity => ("plugin_activity", "toggle plugin activity popup"),
    PortForward => ("port_forward", "port forward"),
    PreviewCycle => ("preview_cycle", "cycle live preview mode"),
    PreviewScrollDown => ("preview_scroll_down", "scroll live preview down"),
    PreviewScrollUp => ("preview_scroll_up", "scroll live preview up"),
    PreviewToggle => ("preview_toggle", "toggle live preview split pane"),
    PreviousLogs => ("previous_logs", "previous logs"),
    PreviousMatch => ("previous_match", "previous match"),
    PreviousSection => ("previous_section", "jump to the previous section"),
    PreviousView => ("previous_view", "previous view"),
    ProviderLogs => ("provider_logs", "provider logs"),
    Quit => ("quit", "quit"),
    Refresh => ("refresh", "refresh"),
    Rename => ("rename", "rename"),
    RestartOrRefresh => ("restart_or_refresh", "restart, sync, rollback, or refresh"),
    Right => ("right", "right"),
    RolloutPause => ("rollout_pause", "pause or resume deployment rollout"),
    Save => ("save", "save"),
    SelectLines => ("select_lines", "start or cancel a line selection"),
    SelectionOtherEnd => ("selection_other_end", "move to the other end of the selection"),
    SetImage => ("set_image", "set image"),
    Shell => ("shell", "shell"),
    ShellOrScale => ("shell_or_scale", "shell or scale through /scale"),
    Sort => ("sort", "sort"),
    SortAge => ("sort_age", "sort by age; repeat to invert"),
    Start => ("start", "start"),
    Stream => ("stream", "stream"),
    Suspend => ("suspend", "suspend sofka to the shell; fg resumes it"),
    SwitchPane => ("switch_pane", "switch pane"),
    SyncSelected => ("sync_selected", "sync selected resources in current app"),
    Taint => ("taint", "taint or untaint nodes"),
    Timeline => ("timeline", "timeline"),
    Json => ("json", "JSON view: raw/record/pretty"),
    Timestamps => ("timestamps", "timestamps"),
    Toggle => ("toggle", "toggle"),
    Transfer => ("transfer", "transfer"),
    Uncordon => ("uncordon", "uncordon"),
    Up => ("up", "up"),
    Wide => ("wide", "wide"),
    Wrap => ("wrap", "wrap"),
    Yaml => ("yaml", "yaml"),
}

impl Action {
    pub(crate) fn log_anchor(self) -> Option<char> {
        match self {
            Self::Anchor0 => Some('0'),
            Self::Anchor1 => Some('1'),
            Self::Anchor2 => Some('2'),
            Self::Anchor3 => Some('3'),
            Self::Anchor4 => Some('4'),
            Self::Anchor5 => Some('5'),
            _ => None,
        }
    }

    pub fn kinds(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Attach | Self::PreviousLogs => Some(&["pods"]),
            Self::Faults => Some(&[
                "workloads",
                "pods",
                "deployments",
                "statefulsets",
                "daemonsets",
                "replicasets",
                "jobs",
                "cronjobs",
                "kustomizations",
                "helmreleases",
                "gitrepositories",
                "helmrepositories",
                "ocirepositories",
                "buckets",
                "resourcesets",
                "fluxinstances",
                "resourcesetinputproviders",
                "terraforms",
                "applications",
                "applicationsets",
                "events",
            ]),
            Self::PortForward => Some(crate::k8s::portforward::ForwardTarget::SUPPORTED_PLURALS),
            Self::Inspect => Some(&["secrets", "persistentvolumeclaims"]),
            Self::Cordon | Self::Uncordon | Self::Drain | Self::Taint => Some(&["nodes"]),
            Self::RolloutPause => Some(&["deployments"]),
            Self::Approve | Self::Deny => Some(&["certificatesigningrequests"]),
            Self::ToggleOwned => Some(&["workloads"]),
            Self::NsResources => Some(&["namespaces"]),
            Self::SetImage => Some(&[
                "pods",
                "deployments",
                "statefulsets",
                "daemonsets",
                "replicasets",
                "replicationcontrollers",
                "helmreleases",
            ]),
            _ => None,
        }
    }

    pub fn page_size(self, page: usize) -> usize {
        match self {
            Self::HalfPageDown | Self::HalfPageUp => (page / 2).max(1),
            _ => page,
        }
    }

    pub const FAVORITE_NAMESPACES: [Self; 9] = [
        Self::FavoriteNamespace1,
        Self::FavoriteNamespace2,
        Self::FavoriteNamespace3,
        Self::FavoriteNamespace4,
        Self::FavoriteNamespace5,
        Self::FavoriteNamespace6,
        Self::FavoriteNamespace7,
        Self::FavoriteNamespace8,
        Self::FavoriteNamespace9,
    ];
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct KeyInput {
    pub action: Option<Action>,
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
}

impl KeyInput {
    pub fn new(action: Option<Action>, key: KeyEvent) -> Self {
        Self {
            action,
            code: key.code,
            modifiers: key.modifiers,
        }
    }
    pub fn event(self) -> KeyEvent {
        KeyEvent::new(self.code, self.modifiers)
    }
    // Whether a character key is typed text rather than a Ctrl or Alt chord.
    // Ctrl+Alt together is AltGr on some terminals and stays text.
    pub fn is_text(self) -> bool {
        self.modifiers.contains(KeyModifiers::CONTROL) == self.modifiers.contains(KeyModifiers::ALT)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    bindings: BTreeMap<&'static str, BTreeMap<Action, Vec<KeyChord>>>,
    labels: BTreeMap<&'static str, BTreeMap<Action, KeyLabels>>,
    cancel_any: bool,
    warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KeyLabels {
    first: String,
    all: String,
}

pub(crate) const LEGACY_PALETTE_KEYS: &[(&str, Action)] = &[
    ("palette_next", Action::Down),
    ("palette_prev", Action::Up),
    ("palette_accept", Action::Accept),
];

const COMPLETION_ACTIONS: &[Action] = &[Action::Down, Action::Up, Action::Accept, Action::Complete];

const GLOBAL: &[(Action, &[&str])] = &[
    (Action::Quit, &["ctrl-c"]),
    (Action::Compact, &["ctrl-e"]),
    (Action::PluginActivity, &["ctrl-alt-t"]),
    (Action::Suspend, &[]),
];
const INPUT: &[(Action, &[&str])] = &[
    (Action::Back, &["esc"]),
    (Action::Backspace, &["backspace", "ctrl-h"]),
    (Action::Accept, &["enter"]),
    (Action::ClearLine, &["ctrl-u"]),
    (
        Action::DeleteWord,
        &["ctrl-w", "alt-backspace", "ctrl-backspace"],
    ),
];
const VIEW_SCOPES: &[&str] = &[
    "table",
    "detail",
    "logs",
    "help",
    "containers",
    "confirm",
    "pulse",
    "xray",
    "explain",
    "timeline",
    "gitops",
    "argocd",
    "adjacent",
    "rbac",
    "diff",
    "events",
    "flux_menu",
    "transfer_menu",
    "port_forwards",
    "skins",
    "snapshots",
    "fleet",
    "find",
    "pvc_explore",
    "dir",
];

const DEFAULTS: &[(&str, Action, &[&str])] = &[
    ("rbac", Action::Accept, &["enter"]),
    ("rbac", Action::Back, &["esc"]),
    ("rbac", Action::Close, &["q"]),
    ("rbac", Action::Down, &["j", "down"]),
    ("rbac", Action::Up, &["k", "up"]),
    ("rbac", Action::First, &["g", "home"]),
    ("rbac", Action::Last, &["G", "end"]),
    ("rbac", Action::Refresh, &["r"]),
    ("rbac", Action::Toggle, &["t"]),
    ("rbac", Action::Left, &["h", "left"]),
    ("rbac", Action::Right, &["l", "right"]),
    ("rbac", Action::PageDown, &["ctrl-f", "pagedown"]),
    ("rbac", Action::PageUp, &["ctrl-b", "pageup"]),
    ("adjacent", Action::Accept, &["enter"]),
    ("adjacent", Action::Back, &["esc"]),
    ("adjacent", Action::Close, &["q"]),
    ("adjacent", Action::Describe, &["d"]),
    ("adjacent", Action::DiscoverChildren, &["c"]),
    ("adjacent", Action::Down, &["j", "down"]),
    ("adjacent", Action::First, &["g", "home"]),
    ("adjacent", Action::Last, &["G", "end"]),
    ("adjacent", Action::Refresh, &["r"]),
    ("adjacent", Action::Up, &["k", "up"]),
    ("adjacent", Action::Yaml, &["y"]),
    ("command", Action::Complete, &["right"]),
    ("command", Action::Down, &["tab", "down"]),
    ("command", Action::Up, &["backtab", "up"]),
    ("confirm", Action::Accept, &["y", "Y", "enter"]),
    ("confirm", Action::Back, &["esc", "n", "N", "q"]),
    ("confirm", Action::PageDown, &["pagedown"]),
    ("confirm", Action::PageUp, &["pageup"]),
    ("prompt", Action::PageDown, &["pagedown"]),
    ("prompt", Action::PageUp, &["pageup"]),
    ("confirm", Action::Cascade, &["c", "C"]),
    ("confirm", Action::Force, &["f", "F"]),
    ("containers", Action::Back, &["esc"]),
    ("containers", Action::Close, &["q"]),
    ("containers", Action::Debug, &["d"]),
    ("containers", Action::Down, &["j", "down"]),
    ("containers", Action::Logs, &["enter", "l"]),
    ("containers", Action::PreviousLogs, &["p"]),
    ("containers", Action::ProviderLogs, &["L"]),
    ("containers", Action::Shell, &["s"]),
    ("containers", Action::Transfer, &["t"]),
    ("containers", Action::Up, &["k", "up"]),
    ("containers", Action::PageDown, &["pagedown"]),
    ("containers", Action::PageUp, &["pageup"]),
    ("context_filter", Action::Down, &["down"]),
    ("context_filter", Action::Up, &["up"]),
    ("context_filter", Action::PageDown, &["pagedown"]),
    ("context_filter", Action::PageUp, &["pageup"]),
    ("contexts", Action::Accept, &["enter"]),
    ("contexts", Action::Back, &["esc"]),
    ("contexts", Action::Down, &["down", "j"]),
    ("contexts", Action::Filter, &["/"]),
    ("contexts", Action::FleetMark, &["space"]),
    ("contexts", Action::Rename, &["r", "R"]),
    ("contexts", Action::Up, &["up", "k"]),
    ("contexts", Action::PageDown, &["pagedown"]),
    ("contexts", Action::PageUp, &["pageup"]),
    ("copy_picker", Action::Down, &["down", "ctrl-n"]),
    ("copy_picker", Action::Up, &["up", "ctrl-p"]),
    ("copy_picker", Action::PageDown, &["pagedown"]),
    ("copy_picker", Action::PageUp, &["pageup"]),
    ("detail", Action::AutoRefresh, &["r"]),
    ("detail", Action::Back, &["esc"]),
    ("detail", Action::Close, &["q"]),
    ("detail", Action::Copy, &["c"]),
    ("detail", Action::CopyLines, &["y"]),
    ("detail", Action::DecodeSecret, &["x"]),
    ("detail", Action::Down, &["j", "down"]),
    ("detail", Action::Edit, &["e"]),
    ("detail", Action::Filter, &["/"]),
    ("detail", Action::First, &["g", "home"]),
    ("detail", Action::Fullscreen, &["F"]),
    ("detail", Action::Last, &["G", "end"]),
    ("detail", Action::Left, &["h", "left"]),
    ("detail", Action::ManagedFields, &["m"]),
    ("detail", Action::NextMatch, &["n"]),
    ("detail", Action::PageDown, &["pagedown", "space", "ctrl-f"]),
    ("detail", Action::PageUp, &["pageup", "ctrl-b"]),
    ("detail", Action::PreviousMatch, &["N"]),
    ("detail", Action::Right, &["l", "right"]),
    ("detail", Action::Save, &["ctrl-s"]),
    ("detail", Action::SelectLines, &["V"]),
    ("detail", Action::SelectionOtherEnd, &["o"]),
    ("detail", Action::Up, &["k", "up"]),
    ("detail", Action::Wrap, &["w"]),
    ("diff", Action::AutoRefresh, &["r"]),
    ("diff", Action::ResetBaseline, &["R"]),
    ("diff", Action::Apply, &["a"]),
    ("diff", Action::Back, &["esc"]),
    ("diff", Action::Close, &["q"]),
    ("diff", Action::Copy, &["c"]),
    ("diff", Action::CopyLines, &["y"]),
    ("diff", Action::Down, &["j", "down"]),
    ("diff", Action::Filter, &["/"]),
    ("diff", Action::First, &["g", "home"]),
    ("diff", Action::Fullscreen, &["F"]),
    ("diff", Action::Last, &["G", "end"]),
    ("diff", Action::Left, &["h", "left"]),
    ("diff", Action::NextMatch, &["n"]),
    ("diff", Action::PageDown, &["pagedown", "space", "ctrl-f"]),
    ("diff", Action::PageUp, &["pageup", "ctrl-b"]),
    ("diff", Action::PreviousMatch, &["N"]),
    ("diff", Action::Right, &["l", "right"]),
    ("diff", Action::Save, &["ctrl-s"]),
    ("diff", Action::SelectLines, &["V"]),
    ("diff", Action::SelectionOtherEnd, &["o"]),
    ("diff", Action::Up, &["k", "up"]),
    ("diff", Action::Wrap, &["w"]),
    ("doc_filter", Action::Down, &["down"]),
    ("doc_filter", Action::Up, &["up"]),
    ("dir", Action::Accept, &["enter"]),
    ("dir", Action::Apply, &["a"]),
    ("dir", Action::Back, &["esc"]),
    ("dir", Action::Close, &["q"]),
    ("dir", Action::Delete, &["d"]),
    ("dir", Action::Down, &["j", "down"]),
    ("dir", Action::Edit, &["e"]),
    ("dir", Action::First, &["g", "home"]),
    ("dir", Action::Last, &["G", "end"]),
    ("dir", Action::PageDown, &["pagedown", "ctrl-f"]),
    ("dir", Action::PageUp, &["pageup", "ctrl-b"]),
    ("dir", Action::Parent, &["backspace", "-"]),
    ("dir", Action::Refresh, &["r"]),
    ("dir", Action::Up, &["k", "up"]),
    ("drain", Action::Down, &["tab", "down"]),
    ("drain", Action::Up, &["backtab", "up"]),
    ("drain", Action::Toggle, &["space"]),
    ("drain", Action::PageUp, &["pageup"]),
    ("drain", Action::PageDown, &["pagedown"]),
    ("events", Action::Back, &["esc"]),
    ("events", Action::Close, &["q"]),
    ("events", Action::Copy, &["c"]),
    ("events", Action::CopyLines, &["y"]),
    ("events", Action::Down, &["j", "down"]),
    ("events", Action::Faults, &["ctrl-z"]),
    ("events", Action::Filter, &["/"]),
    ("events", Action::First, &["g", "home"]),
    ("events", Action::Fullscreen, &["F"]),
    ("events", Action::Last, &["G", "end"]),
    ("events", Action::Left, &["h", "left"]),
    ("events", Action::NextMatch, &["n"]),
    ("events", Action::PageDown, &["pagedown", "space", "ctrl-f"]),
    ("events", Action::PageUp, &["pageup", "ctrl-b"]),
    ("events", Action::PreviousMatch, &["N"]),
    ("events", Action::Right, &["l", "right"]),
    ("events", Action::Save, &["ctrl-s"]),
    ("events", Action::SelectLines, &["V"]),
    ("events", Action::SelectionOtherEnd, &["o"]),
    ("events", Action::Up, &["k", "up"]),
    ("events", Action::Wrap, &["w"]),
    ("explain", Action::Accept, &["enter"]),
    ("explain", Action::AutoRefresh, &["R"]),
    ("explain", Action::Back, &["esc"]),
    ("explain", Action::Close, &["q"]),
    ("explain", Action::Down, &["j", "down"]),
    ("explain", Action::Events, &["E"]),
    ("explain", Action::First, &["g", "home"]),
    ("explain", Action::Last, &["G", "end"]),
    ("explain", Action::Logs, &["l"]),
    ("explain", Action::Refresh, &["r"]),
    ("explain", Action::Up, &["k", "up"]),
    ("explain", Action::Wrap, &["w"]),
    ("find", Action::Accept, &["enter"]),
    ("find", Action::Back, &["esc"]),
    ("find", Action::Close, &["q"]),
    ("find", Action::Down, &["j", "down"]),
    ("find", Action::First, &["g", "home"]),
    ("find", Action::Last, &["G", "end"]),
    ("find", Action::Up, &["k", "up"]),
    ("fleet", Action::Accept, &["enter"]),
    ("fleet", Action::Back, &["esc"]),
    ("fleet", Action::Close, &["q"]),
    ("fleet", Action::Down, &["j", "down"]),
    ("fleet", Action::Refresh, &["r"]),
    ("fleet", Action::Up, &["k", "up"]),
    ("flux_menu", Action::Accept, &["enter"]),
    ("flux_menu", Action::Back, &["esc"]),
    ("flux_menu", Action::Close, &["q"]),
    ("flux_menu", Action::Down, &["j", "down"]),
    ("flux_menu", Action::Up, &["k", "up"]),
    ("flux_menu", Action::PageDown, &["pagedown"]),
    ("flux_menu", Action::PageUp, &["pageup"]),
    ("argocd", Action::Accept, &["enter"]),
    ("argocd", Action::ActionMenu, &["t"]),
    ("argocd", Action::Back, &["esc"]),
    ("argocd", Action::Close, &["q"]),
    ("argocd", Action::DiscoverChildren, &["c"]),
    ("argocd", Action::Down, &["j", "down"]),
    ("argocd", Action::First, &["g", "home"]),
    ("argocd", Action::Last, &["G", "end"]),
    ("argocd", Action::Mark, &["space"]),
    ("argocd", Action::Refresh, &["r"]),
    ("argocd", Action::SyncSelected, &["s"]),
    ("argocd", Action::Up, &["k", "up"]),
    ("argocd", Action::Wrap, &["w"]),
    ("gitops", Action::Accept, &["enter"]),
    ("gitops", Action::Back, &["esc"]),
    ("gitops", Action::Close, &["q"]),
    ("gitops", Action::Down, &["j", "down"]),
    ("gitops", Action::First, &["g", "home"]),
    ("gitops", Action::Last, &["G", "end"]),
    ("gitops", Action::Refresh, &["r"]),
    ("gitops", Action::Up, &["k", "up"]),
    ("gitops", Action::Wrap, &["w"]),
    ("help", Action::Back, &["esc"]),
    ("help", Action::Close, &["q", "?"]),
    ("help", Action::Down, &["j", "down"]),
    ("help", Action::Filter, &["/"]),
    ("help", Action::First, &["g", "home"]),
    ("help", Action::Last, &["G", "end"]),
    ("help", Action::NextSection, &["]"]),
    ("help", Action::PageDown, &["pagedown", "space", "ctrl-f"]),
    ("help", Action::PageUp, &["pageup", "ctrl-b"]),
    ("help", Action::PreviousSection, &["["]),
    ("help", Action::Up, &["k", "up"]),
    ("log_filter", Action::Down, &["down"]),
    ("log_filter", Action::Up, &["up"]),
    ("logs", Action::AllContainers, &["a"]),
    ("logs", Action::Anchor0, &["0"]),
    ("logs", Action::Anchor1, &["1"]),
    ("logs", Action::Anchor2, &["2"]),
    ("logs", Action::Anchor3, &["3"]),
    ("logs", Action::Anchor4, &["4"]),
    ("logs", Action::Anchor5, &["5"]),
    ("logs", Action::Back, &["esc"]),
    ("logs", Action::Clear, &["z"]),
    ("logs", Action::Close, &["q"]),
    ("logs", Action::Copy, &["c"]),
    ("logs", Action::CopyLines, &["y"]),
    ("logs", Action::Down, &["j", "down"]),
    ("logs", Action::Filter, &["/"]),
    ("logs", Action::First, &["g", "home"]),
    ("logs", Action::Follow, &["s", "f"]),
    ("logs", Action::Fullscreen, &["F"]),
    ("logs", Action::Last, &["G", "end"]),
    ("logs", Action::Left, &["h", "left"]),
    ("logs", Action::Lookback, &["T"]),
    ("logs", Action::LogMarker, &["m"]),
    ("logs", Action::LogWarnings, &["ctrl-z"]),
    ("logs", Action::PageDown, &["pagedown", "space", "ctrl-f"]),
    ("logs", Action::PageUp, &["pageup", "ctrl-b"]),
    ("logs", Action::Right, &["l", "right"]),
    ("logs", Action::Save, &["ctrl-s"]),
    ("logs", Action::SelectLines, &["V"]),
    ("logs", Action::SelectionOtherEnd, &["o"]),
    ("logs", Action::Stream, &["x"]),
    ("logs", Action::Json, &["J"]),
    ("logs", Action::Timestamps, &["t"]),
    ("logs", Action::Up, &["k", "up"]),
    ("logs", Action::Wrap, &["w"]),
    ("namespaces", Action::Down, &["down"]),
    ("namespaces", Action::Up, &["up"]),
    ("namespaces", Action::PageDown, &["pagedown"]),
    ("namespaces", Action::PageUp, &["pageup"]),
    ("plugin_form", Action::Down, &["tab", "down"]),
    ("plugin_form", Action::Left, &["left"]),
    ("plugin_form", Action::Right, &["right"]),
    ("plugin_form", Action::Up, &["backtab", "up"]),
    ("port_forward_picker", Action::Accept, &["enter"]),
    ("port_forward_picker", Action::Back, &["esc"]),
    ("port_forward_picker", Action::Close, &["q"]),
    ("port_forward_picker", Action::Down, &["j", "down"]),
    ("port_forward_picker", Action::Edit, &["e"]),
    ("port_forward_picker", Action::Up, &["k", "up"]),
    ("port_forward_picker", Action::PageDown, &["pagedown"]),
    ("port_forward_picker", Action::PageUp, &["pageup"]),
    ("port_forwards", Action::Back, &["esc"]),
    ("port_forwards", Action::Close, &["q"]),
    ("port_forwards", Action::Down, &["j", "down"]),
    ("port_forwards", Action::Start, &["enter"]),
    ("port_forwards", Action::Toggle, &["x", "s"]),
    ("port_forwards", Action::Up, &["k", "up"]),
    ("pulse", Action::Back, &["esc"]),
    ("pulse", Action::Close, &["q"]),
    ("pulse", Action::Refresh, &["r"]),
    ("pvc_explore", Action::Accept, &["enter"]),
    ("pvc_explore", Action::Back, &["esc"]),
    ("pvc_explore", Action::Close, &["q"]),
    ("pvc_explore", Action::Copy, &["c"]),
    ("pvc_explore", Action::Down, &["j", "down"]),
    ("pvc_explore", Action::First, &["g", "home"]),
    ("pvc_explore", Action::Last, &["G", "end"]),
    ("pvc_explore", Action::Left, &["left"]),
    ("pvc_explore", Action::Parent, &["backspace", "-"]),
    ("pvc_explore", Action::Refresh, &["r"]),
    ("pvc_explore", Action::Right, &["right"]),
    ("pvc_explore", Action::Shell, &["s"]),
    ("pvc_explore", Action::SwitchPane, &["tab", "backtab"]),
    ("pvc_explore", Action::Up, &["k", "up"]),
    ("set_image", Action::Accept, &["enter"]),
    ("set_image", Action::Back, &["esc"]),
    ("set_image", Action::Close, &["q"]),
    ("set_image", Action::Down, &["j", "down"]),
    ("set_image", Action::Up, &["k", "up"]),
    ("set_image", Action::PageDown, &["pagedown"]),
    ("set_image", Action::PageUp, &["pageup"]),
    ("skins", Action::Accept, &["enter"]),
    ("skins", Action::Back, &["esc"]),
    ("skins", Action::Close, &["q"]),
    ("skins", Action::Down, &["j", "down"]),
    ("skins", Action::Up, &["k", "up"]),
    ("skins", Action::PageDown, &["pagedown"]),
    ("skins", Action::PageUp, &["pageup"]),
    ("snapshots", Action::Accept, &["enter"]),
    ("snapshots", Action::Back, &["esc"]),
    ("snapshots", Action::Close, &["q"]),
    ("snapshots", Action::Delete, &["d"]),
    ("snapshots", Action::Down, &["j", "down"]),
    ("snapshots", Action::Up, &["k", "up"]),
    ("snapshots", Action::PageDown, &["pagedown"]),
    ("snapshots", Action::PageUp, &["pageup"]),
    ("sort_picker", Action::Down, &["down", "ctrl-n"]),
    ("sort_picker", Action::Up, &["up", "ctrl-p"]),
    ("sort_picker", Action::PageDown, &["pagedown"]),
    ("sort_picker", Action::PageUp, &["pageup"]),
    ("table", Action::ActionMenu, &["t"]),
    ("table", Action::Adjacent, &["u"]),
    ("table", Action::AllNamespaces, &["0"]),
    ("table", Action::Annotate, &[]),
    ("table", Action::ApiResources, &["ctrl-a"]),
    ("table", Action::FavoriteNamespace1, &["1"]),
    ("table", Action::FavoriteNamespace2, &["2"]),
    ("table", Action::FavoriteNamespace3, &["3"]),
    ("table", Action::FavoriteNamespace4, &["4"]),
    ("table", Action::FavoriteNamespace5, &["5"]),
    ("table", Action::FavoriteNamespace6, &["6"]),
    ("table", Action::FavoriteNamespace7, &["7"]),
    ("table", Action::FavoriteNamespace8, &["8"]),
    ("table", Action::FavoriteNamespace9, &["9"]),
    ("table", Action::Approve, &["V"]),
    ("table", Action::Attach, &["a"]),
    ("table", Action::Back, &["esc"]),
    ("table", Action::Contexts, &[]),
    ("table", Action::CopyCell, &["Y"]),
    ("table", Action::CopyName, &["c"]),
    ("table", Action::Cordon, &["C"]),
    ("table", Action::Delete, &["ctrl-d"]),
    ("table", Action::Deny, &["N"]),
    ("table", Action::Describe, &["d"]),
    ("table", Action::Down, &["j", "down"]),
    ("table", Action::Drain, &["D"]),
    ("table", Action::Edit, &["e"]),
    ("table", Action::Events, &["E"]),
    ("table", Action::Exit, &["q"]),
    ("table", Action::Explain, &["X"]),
    ("table", Action::Faults, &["ctrl-z"]),
    ("table", Action::Filter, &["/"]),
    ("table", Action::First, &["g", "home"]),
    ("table", Action::ForceDelete, &["ctrl-k"]),
    ("table", Action::HistoryBack, &["["]),
    ("table", Action::HistoryForward, &["]"]),
    ("table", Action::Inspect, &["x"]),
    ("table", Action::InvertSort, &["I"]),
    ("table", Action::Label, &[]),
    ("table", Action::Last, &["G", "end"]),
    ("table", Action::Left, &["left"]),
    ("table", Action::Logs, &["l"]),
    ("table", Action::Mark, &["space"]),
    ("table", Action::MarkRange, &["ctrl-space"]),
    ("table", Action::RangeDown, &["shift-down"]),
    ("table", Action::RangeUp, &["shift-up"]),
    ("table", Action::Namespaces, &["n"]),
    ("table", Action::NamespaceSelected, &["W"]),
    ("table", Action::NextView, &["tab"]),
    ("table", Action::NsResources, &["R"]),
    ("table", Action::Node, &["o"]),
    ("table", Action::Open, &["enter"]),
    ("table", Action::Owner, &["J"]),
    ("table", Action::PageDown, &["pagedown", "ctrl-f"]),
    ("table", Action::PageUp, &["pageup", "ctrl-b"]),
    ("table", Action::PortForward, &["f", "F"]),
    ("table", Action::PreviewCycle, &["alt-m"]),
    ("table", Action::PreviewScrollDown, &["alt-down"]),
    ("table", Action::PreviewScrollUp, &["alt-up"]),
    ("table", Action::PreviewToggle, &["alt-p"]),
    ("table", Action::PreviousLogs, &["p"]),
    ("table", Action::PreviousView, &["backtab"]),
    ("table", Action::ProviderLogs, &["L"]),
    ("table", Action::Refresh, &["ctrl-r"]),
    ("table", Action::RestartOrRefresh, &["r"]),
    ("table", Action::Right, &["right"]),
    ("table", Action::RolloutPause, &["P"]),
    ("table", Action::SetImage, &["i"]),
    ("table", Action::ShellOrScale, &["s"]),
    ("table", Action::Sort, &["S"]),
    ("table", Action::SortAge, &["A"]),
    ("table", Action::Taint, &[]),
    ("table", Action::Timeline, &["T"]),
    ("table", Action::ToggleOwned, &["O"]),
    ("table", Action::Uncordon, &["U"]),
    ("table", Action::Up, &["k", "up"]),
    ("table", Action::Wide, &["w"]),
    ("table", Action::Yaml, &["y"]),
    ("timeline", Action::Back, &["esc"]),
    ("timeline", Action::Close, &["q"]),
    ("timeline", Action::Down, &["j", "down"]),
    ("timeline", Action::First, &["g", "home"]),
    ("timeline", Action::Last, &["G", "end"]),
    ("timeline", Action::Up, &["k", "up"]),
    ("transfer_menu", Action::Accept, &["enter"]),
    ("transfer_menu", Action::Back, &["esc"]),
    ("transfer_menu", Action::Close, &["q"]),
    ("transfer_menu", Action::Down, &["j", "down"]),
    ("transfer_menu", Action::Up, &["k", "up"]),
    ("transfer_menu", Action::PageDown, &["pagedown"]),
    ("transfer_menu", Action::PageUp, &["pageup"]),
    ("xray", Action::Back, &["esc"]),
    ("xray", Action::Close, &["q"]),
    ("xray", Action::Down, &["j", "down"]),
    ("xray", Action::First, &["g", "home"]),
    ("xray", Action::Last, &["G", "end"]),
    ("xray", Action::Logs, &["enter", "l"]),
    ("xray", Action::Refresh, &["r"]),
    ("xray", Action::Up, &["k", "up"]),
];
const TEXT_SCOPES: &[&str] = &[
    "drain",
    "command",
    "filter",
    "log_filter",
    "doc_filter",
    "prompt",
    "plugin_form",
    "sort_picker",
    "copy_picker",
    "namespaces",
    "context_filter",
];
const NAVIGATION_ACTIONS: &[Action] = &[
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
    Action::Back,
    Action::Close,
    Action::Command,
    Action::Help,
];
impl Default for Keymap {
    fn default() -> Self {
        static DEFAULT: OnceLock<Keymap> = OnceLock::new();
        DEFAULT
            .get_or_init(|| {
                let mut bindings: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
                for &(scope, action, chords) in DEFAULTS {
                    bindings.entry(scope).or_default().insert(
                        action,
                        chords
                            .iter()
                            .map(|s| KeyChord::parse(s).expect("valid default key"))
                            .collect(),
                    );
                }
                for &scope in TEXT_SCOPES {
                    bindings.entry(scope).or_default();
                }
                for actions in bindings.values_mut() {
                    if actions.contains_key(&Action::PageDown) {
                        actions.insert(Action::HalfPageDown, Vec::new());
                        actions.insert(Action::HalfPageUp, Vec::new());
                    }
                }
                for (&scope, actions) in &mut bindings {
                    for &(action, chords) in GLOBAL
                        .iter()
                        .chain(INPUT.iter().filter(|_| TEXT_SCOPES.contains(&scope)))
                    {
                        actions.insert(
                            action,
                            chords
                                .iter()
                                .map(|s| KeyChord::parse(s).expect("valid default key"))
                                .collect(),
                        );
                    }
                    if VIEW_SCOPES.contains(&scope) {
                        actions.insert(Action::Command, vec![KeyChord::parse(":").unwrap()]);
                        if scope != "help" {
                            actions.insert(Action::Help, vec![KeyChord::parse("?").unwrap()]);
                        }
                    }
                }
                for (&scope, actions) in &mut bindings {
                    if scope == "command" {
                        continue;
                    }
                    for chords in actions.values_mut() {
                        let shifted: Vec<_> = chords
                            .iter()
                            .filter(|c| {
                                !c.ctrl
                                    && !c.alt
                                    && !c.shift
                                    && !(scope == "table"
                                        && matches!(c.code, KeyCode::Up | KeyCode::Down))
                                    && matches!(
                                        c.code,
                                        KeyCode::Up
                                            | KeyCode::Down
                                            | KeyCode::Left
                                            | KeyCode::Right
                                            | KeyCode::PageUp
                                            | KeyCode::PageDown
                                            | KeyCode::Home
                                            | KeyCode::End
                                    )
                            })
                            .map(|c| KeyChord { shift: true, ..*c })
                            .collect();
                        chords.extend(shifted);
                    }
                }
                let mut map = Keymap {
                    bindings,
                    labels: BTreeMap::new(),
                    cancel_any: true,
                    warnings: Vec::new(),
                };
                map.cache_labels();
                map
            })
            .clone()
    }
}

impl Keymap {
    pub fn compile(cfg: &KeysConfig) -> Result<Self, Vec<String>> {
        let Some(settings) = cfg.0.as_table() else {
            return Err(vec!["keys: expected a table".into()]);
        };
        let mut map = Self::default();
        let mut errors = Vec::new();
        let mut overrides = BTreeMap::new();
        for (scope, value) in settings {
            if let Some((_, action)) = LEGACY_PALETTE_KEYS.iter().find(|(name, _)| scope == name) {
                map.warnings.push(format!(
                    "keys.{scope}: legacy setting ignored; move its value to [keys.command] {}",
                    action.name()
                ));
                continue;
            }
            if !matches!(scope.as_str(), "global" | "navigation" | "input")
                && !map.bindings.contains_key(scope.as_str())
            {
                errors.push(format!("keys.{scope}: unknown scope"));
                continue;
            }
            let Some(actions) = value.as_table() else {
                errors.push(format!("keys.{scope}: expected a table of actions"));
                continue;
            };
            for (name, spec) in actions {
                let targets = map.targets(scope, name);
                if targets.is_empty() {
                    errors.push(format!("keys.{scope}.{name}: unsupported action"));
                    continue;
                }
                let chords = parse_chords(spec, &format!("keys.{scope}.{name}"), &mut errors);
                overrides.insert((scope.as_str(), name.as_str()), (targets, chords));
            }
        }
        for shared in [true, false] {
            for (&(scope, _), (targets, chords)) in &overrides {
                if matches!(scope, "global" | "navigation" | "input") != shared {
                    continue;
                }
                for &(target, action) in targets {
                    map.bindings
                        .get_mut(target)
                        .unwrap()
                        .insert(action, chords.clone());
                }
            }
        }
        let command_settings = settings.get("command").and_then(toml::Value::as_table);
        let scoped =
            |action: Action| command_settings.is_some_and(|c| c.contains_key(action.name()));
        for &action in COMPLETION_ACTIONS {
            if !scoped(action) {
                continue;
            }
            let chords = map.chords("command", action).to_vec();
            for &(edit, _) in INPUT {
                if COMPLETION_ACTIONS.contains(&edit) {
                    continue;
                }
                map.bindings
                    .get_mut("command")
                    .unwrap()
                    .get_mut(&edit)
                    .unwrap()
                    .retain(|c| !chords.iter().any(|other| overlaps(c, other)));
            }
        }
        for &scope in TEXT_SCOPES {
            let bindings = map.bindings.get_mut(scope).unwrap();
            for action in [Action::HalfPageUp, Action::HalfPageDown] {
                if overrides.contains_key(&(scope, action.name())) {
                    continue;
                }
                let Some(chords) = bindings.get(&action) else {
                    continue;
                };
                let kept: Vec<_> = chords
                    .iter()
                    .filter(|c| {
                        (c.ctrl || c.alt || !matches!(c.code, KeyCode::Char(_)))
                            && !bindings.iter().any(|(&other, others)| {
                                !matches!(other, Action::HalfPageUp | Action::HalfPageDown)
                                    && others.iter().any(|o| overlaps(c, o))
                            })
                    })
                    .copied()
                    .collect();
                bindings.insert(action, kept);
            }
        }
        for scope in ["doc_filter", "log_filter"] {
            let bindings = map.bindings.get_mut(scope).unwrap();
            for action in [Action::Up, Action::Down] {
                if overrides
                    .values()
                    .any(|(targets, _)| targets.contains(&(scope, action)))
                {
                    continue;
                }
                let taken: Vec<KeyChord> = bindings
                    .iter()
                    .filter(|&(&other, _)| other != action)
                    .flat_map(|(_, chords)| chords.iter().copied())
                    .collect();
                bindings
                    .get_mut(&action)
                    .unwrap()
                    .retain(|c| !taken.iter().any(|o| overlaps(c, o)));
            }
        }
        let ctrl_h = KeyChord::parse("ctrl-h").unwrap();
        for &scope in TEXT_SCOPES {
            let explicit_backspace = overrides
                .values()
                .any(|(targets, _)| targets.contains(&(scope, Action::Backspace)));
            let bindings = map.bindings.get_mut(scope).unwrap();
            if !explicit_backspace
                && bindings.iter().any(|(&action, chords)| {
                    action != Action::Backspace && chords.iter().any(|c| overlaps(c, &ctrl_h))
                })
            {
                bindings
                    .get_mut(&Action::Backspace)
                    .unwrap()
                    .retain(|c| !overlaps(c, &ctrl_h));
            }
        }
        map.cancel_any = !settings
            .get("confirm")
            .and_then(toml::Value::as_table)
            .is_some_and(|s| s.contains_key("back"));
        for (scope, bindings) in &map.bindings {
            let entries: Vec<_> = bindings.iter().collect();
            for (i, (action, chords)) in entries.iter().enumerate() {
                for (other, other_chords) in &entries[i + 1..] {
                    if let Some(chord) = chords
                        .iter()
                        .find(|c| other_chords.iter().any(|o| overlaps(c, o)))
                    {
                        errors.push(format!(
                            "keys.{scope}: {} conflicts between {} and {}",
                            chord.label(),
                            action.name(),
                            other.name()
                        ));
                    }
                }
            }
        }
        if errors.is_empty() {
            map.cache_labels();
            Ok(map)
        } else {
            Err(errors)
        }
    }

    fn targets(&self, scope: &str, name: &str) -> Vec<(&'static str, Action)> {
        self.bindings
            .iter()
            .filter_map(|(&target, bindings)| {
                let action = bindings.keys().find(|a| a.name() == name).copied()?;
                let applies = match scope {
                    "global" => GLOBAL.iter().any(|&(a, _)| a == action),
                    "input" => {
                        TEXT_SCOPES.contains(&target) && INPUT.iter().any(|&(a, _)| a == action)
                    }
                    "navigation" => {
                        (!TEXT_SCOPES.contains(&target)
                            || matches!(action, Action::HalfPageUp | Action::HalfPageDown))
                            && NAVIGATION_ACTIONS.contains(&action)
                            && !(target == "confirm" && action == Action::Back)
                    }
                    _ => scope == target,
                };
                applies.then_some((target, action))
            })
            .collect()
    }

    pub fn is_default(&self) -> bool {
        let defaults = Self::default();
        self.bindings == defaults.bindings && self.cancel_any == defaults.cancel_any
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub(crate) fn wheel_action(&self, scope: &str, down: bool) -> Option<Action> {
        if scope == "confirm" {
            self.cancel_any.then_some(Action::Back)
        } else {
            Some(if down { Action::Down } else { Action::Up })
        }
    }

    pub fn action(&self, scope: &str, key: &KeyEvent) -> Option<Action> {
        self.bindings
            .get(scope)?
            .iter()
            .find_map(|(&action, chords)| chords.iter().any(|c| c.matches(key)).then_some(action))
            .or_else(|| (scope == "confirm" && self.cancel_any).then_some(Action::Back))
    }

    pub fn chords(&self, scope: &str, action: Action) -> &[KeyChord] {
        self.bindings
            .get(scope)
            .and_then(|b| b.get(&action))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn cache_labels(&mut self) {
        self.labels = self
            .bindings
            .iter()
            .map(|(&scope, bindings)| {
                let labels = bindings
                    .iter()
                    .map(|(&action, chords)| {
                        let labels: Vec<_> = chords.iter().map(KeyChord::label).collect();
                        let first = labels.first().cloned().unwrap_or_else(|| "unbound".into());
                        let all = if labels.is_empty() {
                            first.clone()
                        } else {
                            labels.join(" / ")
                        };
                        (action, KeyLabels { first, all })
                    })
                    .collect();
                (scope, labels)
            })
            .collect();
    }

    pub fn label(&self, scope: &str, action: Action) -> &str {
        self.labels
            .get(scope)
            .and_then(|labels| labels.get(&action))
            .map_or("unbound", |labels| labels.all.as_str())
    }

    pub fn first_label(&self, scope: &str, action: Action) -> &str {
        self.labels
            .get(scope)
            .and_then(|labels| labels.get(&action))
            .map_or("unbound", |labels| labels.first.as_str())
    }

    pub fn entries(&self) -> impl Iterator<Item = (&'static str, Action, &[KeyChord])> {
        self.bindings.iter().flat_map(|(&scope, bindings)| {
            bindings
                .iter()
                .map(move |(&action, chords)| (scope, action, chords.as_slice()))
        })
    }
}

pub(crate) fn parse_chords(
    spec: &toml::Value,
    path: &str,
    errors: &mut Vec<String>,
) -> Vec<KeyChord> {
    let values = match spec {
        toml::Value::String(_) => std::slice::from_ref(spec),
        toml::Value::Array(values) => values,
        _ => {
            errors.push(format!(
                "{path}: expected a key string or an array of key strings"
            ));
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for value in values {
        let Some(value) = value.as_str() else {
            errors.push(format!(
                "{path}: expected a key string, got {}",
                value.type_str()
            ));
            continue;
        };
        match KeyChord::parse(value) {
            Ok(chord) => {
                if !out.iter().any(|other| overlaps(&chord, other)) {
                    out.push(chord);
                }
            }
            Err(error) => errors.push(format!("{path}: {error}")),
        }
    }
    out
}

pub fn hidden_bindings(
    keymap: &Keymap,
    plugins: &[crate::config::Plugin],
    bookmarks: &[crate::config::Bookmark],
    workspaces: &[crate::config::Workspace],
) -> Vec<String> {
    let mut warnings = Vec::new();
    for (kind, name, binding, resources) in plugins
        .iter()
        .map(|p| {
            (
                "plugin",
                p.name.as_str(),
                Some(p.key.as_str()),
                p.scopes.as_slice(),
            )
        })
        .chain(
            bookmarks
                .iter()
                .map(|b| ("bookmark", b.name.as_str(), b.key.as_deref(), &[][..])),
        )
        .chain(
            workspaces
                .iter()
                .map(|w| ("workspace", w.name.as_str(), w.key.as_deref(), &[][..])),
        )
    {
        if let Some(binding) = binding
            && let Ok(chord) = KeyChord::parse(binding)
        {
            for (scope, action, chords) in keymap.entries() {
                if scope == "table"
                    && action != Action::Faults
                    && action != Action::ApiResources
                    && action.kinds().is_none_or(|kinds| {
                        resources.is_empty()
                            || resources.iter().any(|s| kinds.contains(&s.as_str()))
                    })
                    && chords.iter().any(|other| overlaps(&chord, other))
                {
                    warnings.push(format!("{kind} {name:?}: {} is hidden by keys.table.{} when that action is available", chord.label(), action.name()));
                }
            }
        }
    }
    warnings
}

pub(crate) fn overlaps(a: &KeyChord, b: &KeyChord) -> bool {
    let event = |c: &KeyChord| {
        let mut modifiers = KeyModifiers::NONE;
        modifiers.set(KeyModifiers::CONTROL, c.ctrl);
        modifiers.set(KeyModifiers::ALT, c.alt);
        modifiers.set(KeyModifiers::SHIFT, c.shift);
        KeyEvent::new(c.code, modifiers)
    };
    a.matches(&event(b)) || b.matches(&event(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(text: &str) -> Result<Keymap, Vec<String>> {
        let cfg: crate::config::Config = toml::from_str(text).unwrap();
        Keymap::compile(&cfg.keys)
    }

    #[test]
    fn defaults_have_no_conflicts() {
        assert_eq!(compile("").unwrap(), Keymap::default());
    }

    #[test]
    fn search_prompt_scroll_defaults_yield_to_explicit_bindings() {
        for scope in ["doc_filter", "log_filter"] {
            let map = compile(&format!("[keys.{scope}]\nback = 'down'\naccept = 'up'")).unwrap();
            let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
            assert_eq!(map.action(scope, &key(KeyCode::Down)), Some(Action::Back));
            assert_eq!(map.action(scope, &key(KeyCode::Up)), Some(Action::Accept));
            assert_eq!(
                compile(&format!("[keys.{scope}]\nback = 'down'\ndown = 'down'")).unwrap_err(),
                vec![format!(
                    "keys.{scope}: down conflicts between back and down"
                )]
            );
        }
    }

    #[test]
    fn contexts_is_an_unbound_table_action_with_normal_validation() {
        assert_eq!(
            Keymap::default().label("table", Action::Contexts),
            "unbound"
        );
        let map = compile("[keys.table]\ncontexts = 'ctrl-y'").unwrap();
        assert_eq!(
            map.action(
                "table",
                &KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)
            ),
            Some(Action::Contexts)
        );
        assert_eq!(
            compile("[keys.table]\ncontexts = 'n'").unwrap_err(),
            vec!["keys.table: n conflicts between contexts and namespaces"]
        );
        assert_eq!(
            compile("[keys.logs]\ncontexts = 'ctrl-y'").unwrap_err(),
            vec!["keys.logs.contexts: unsupported action"]
        );
    }

    #[test]
    fn faults_is_configurable_in_the_events_view_but_no_other_document_view() {
        let map = compile("[keys.events]\nfaults = 'f6'").unwrap();
        assert_eq!(
            map.action("events", &KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE)),
            Some(Action::Faults)
        );
        for scope in ["detail", "diff"] {
            assert_eq!(
                compile(&format!("[keys.{scope}]\nfaults = 'f6'")).unwrap_err(),
                vec![format!("keys.{scope}.faults: unsupported action")]
            );
        }
    }

    #[test]
    fn custom_ctrl_h_bindings_override_only_the_inherited_alias() {
        let ctrl_h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL);
        for (text, scope, action) in [
            (
                "[keys.namespaces]\ndown = 'ctrl-h'",
                "namespaces",
                Action::Down,
            ),
            (
                "[keys.global]\ncompact = 'ctrl-h'",
                "filter",
                Action::Compact,
            ),
            (
                "[keys.input]\nclear_line = 'ctrl-h'",
                "filter",
                Action::ClearLine,
            ),
        ] {
            let map = compile(text).unwrap();
            assert_eq!(map.action(scope, &ctrl_h), Some(action));
            assert_eq!(map.label(scope, Action::Backspace), "backspace");
            assert_eq!(
                map.action(
                    scope,
                    &KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
                ),
                Some(Action::Backspace)
            );
        }
        for text in [
            "[keys.namespaces]\ndown = 'ctrl-h'\nbackspace = ['backspace', 'ctrl-h']",
            "[keys.input]\nbackspace = ['backspace', 'ctrl-h']\n[keys.namespaces]\ndown = 'ctrl-h'",
        ] {
            assert!(
                compile(text)
                    .unwrap_err()
                    .iter()
                    .any(|e| e.contains("conflicts"))
            );
        }
    }

    #[test]
    fn paging_requires_releasing_delete_and_keeps_text_editing() {
        let text = r#"
            [keys.navigation]
            page_up = ["pageup", "ctrl-b", "ctrl-u"]
            page_down = ["pagedown", "ctrl-f", "ctrl-d"]
        "#;
        let errors = compile(text).unwrap_err().join("\n");
        assert!(errors.contains("keys.table"), "{errors}");
        assert!(errors.contains("ctrl-d"), "{errors}");
        assert!(errors.contains("delete"), "{errors}");
        assert!(errors.contains("page_down"), "{errors}");
        let map = compile(&format!("{text}\n[keys.table]\ndelete = 'alt-d'\n")).unwrap();
        for scope in ["table", "detail", "diff", "events", "help", "logs"] {
            assert_eq!(
                map.action(
                    scope,
                    &KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)
                ),
                Some(Action::PageDown)
            );
        }
        assert_eq!(
            map.action(
                "prompt",
                &KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)
            ),
            Some(Action::ClearLine)
        );
    }

    #[test]
    fn resource_and_log_shortcuts_support_overrides_and_conflicts() {
        for (scope, action, default, custom) in [
            ("table", Action::SortAge, 'A', "f8"),
            ("table", Action::NamespaceSelected, 'W', "f9"),
            ("logs", Action::LogMarker, 'm', "f10"),
        ] {
            let key = KeyEvent::new(KeyCode::Char(default), KeyModifiers::NONE);
            assert_eq!(Keymap::default().action(scope, &key), Some(action));
            let setting = format!("[keys.{scope}]\n{} = '{custom}'", action.name());
            let map = compile(&setting).unwrap();
            assert_eq!(map.label(scope, action), custom);
            assert_eq!(map.action(scope, &key), None);
            let disabled = compile(&format!("[keys.{scope}]\n{} = []", action.name())).unwrap();
            assert_eq!(disabled.action(scope, &key), None);
            let conflict = format!("[keys.{scope}]\n{} = 'w'", action.name());
            assert!(
                compile(&conflict)
                    .unwrap_err()
                    .iter()
                    .any(|e| e.contains("conflicts"))
            );
        }
        let map = Keymap::default();
        for (scope, key, action) in [
            ("table", 'a', Action::Attach),
            ("table", 'w', Action::Wide),
            ("logs", 'w', Action::Wrap),
        ] {
            assert_eq!(
                map.action(
                    scope,
                    &KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)
                ),
                Some(action)
            );
        }
    }

    #[test]
    fn local_override_replaces_shared_keys_and_empty_array_disables() {
        let map = compile(
            r#"
            [keys.navigation]
            page_down = "alt-d"
            [keys.logs]
            page_down = []
            [keys.table]
            page_down = ["f8", "f9"]
        "#,
        )
        .unwrap();
        assert_eq!(map.label("table", Action::PageDown), "f8 / f9");
        assert_eq!(map.label("logs", Action::PageDown), "unbound");
        assert_eq!(map.label("help", Action::PageDown), "alt-d");
        assert_eq!(
            map.action(
                "table",
                &KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)
            ),
            None
        );
    }

    #[test]
    fn equivalent_key_spellings_cannot_bypass_conflict_checks() {
        for text in [
            "[keys.table]\npage_up = 'ctrl-D'",
            "[keys.table]\npage_up = 'shift-tab'",
            "[keys.table]\npage_up = 'shift-g'",
        ] {
            assert!(
                compile(text)
                    .unwrap_err()
                    .iter()
                    .any(|e| e.contains("conflicts")),
                "{text}"
            );
        }
        let map = compile("[keys.table]\npage_up = ['ctrl-u', 'control-U']").unwrap();
        assert_eq!(map.chords("table", Action::PageUp).len(), 1);
    }

    #[test]
    fn invalid_scopes_actions_and_chords_report_the_path() {
        for (text, path) in [
            ("[keys.table]\npaeg_up = 'f8'", "keys.table.paeg_up"),
            ("[keys.unknown]", "keys.unknown"),
            ("[keys.unknown]\npage_up = 'f8'", "keys.unknown"),
            ("[keys.input]\npage_up = 'f8'", "keys.input.page_up"),
            ("[keys.table]\npage_up = 'hyper-u'", "keys.table.page_up"),
            (
                "[keys.table]\npage_up = ['ctrl-u', 'shift--']",
                "keys.table.page_up",
            ),
        ] {
            assert!(
                compile(text).unwrap_err().iter().any(|e| e.contains(path)),
                "{text}"
            );
        }
    }

    #[test]
    fn unmigrated_palette_fields_warn_and_keep_scoped_settings() {
        let map = compile("[keys]\npalette_next = 'ctrl-n'\n[keys.command]\ndown = 'f8'").unwrap();
        assert_eq!(map.label("command", Action::Down), "f8");
        assert!(map.warnings()[0].contains("[keys.command] down"));
    }

    #[test]
    fn global_quit_and_compact_are_reassignable() {
        let map = compile(
            r#"
            [keys.global]
            quit = "alt-q"
            compact = []
            [keys.command]
            accept = "ctrl-c"
        "#,
        )
        .unwrap();
        assert_eq!(map.label("table", Action::Quit), "alt-q");
        assert_eq!(map.label("prompt", Action::Compact), "unbound");
        assert_eq!(map.label("command", Action::Accept), "ctrl-c");
    }
}
