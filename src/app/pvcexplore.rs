use super::*;

use std::path::PathBuf;

use crate::app::actions::SHELL_FALLBACK;
use crate::pvcexplore::{
    self as pvc, Entry, HELPER_ANNOTATION, HELPER_MOUNT, HELPER_PREFIX, Mount,
};

const LIST_TIMEOUT: Duration = Duration::from_secs(20);

const HELPER_READY_TIMEOUT: Duration = Duration::from_secs(90);
const HELPER_POLL: Duration = Duration::from_millis(500);

pub(super) struct TrackedPvcHelper {
    pub(super) client: Client,
    pub(super) namespace: String,
    pub(super) pod: String,
    pub(super) active_claims: HashSet<StatusClaim>,
    pub(super) pending_delete: bool,
}

#[derive(Default)]
pub(super) struct PvcHelperState {
    pub(super) active: Vec<TrackedPvcHelper>,
    recently_deleted: std::collections::VecDeque<(String, String)>,
}

impl PvcHelperState {
    fn note_deleted(&mut self, namespace: &str, pod: &str) {
        let key = (namespace.to_string(), pod.to_string());
        if !self.recently_deleted.contains(&key) {
            if self.recently_deleted.len() >= 32 {
                self.recently_deleted.pop_front();
            }
            self.recently_deleted.push_back(key);
        }
    }

    fn take_deleted(&mut self, namespace: &str, pod: &str) -> bool {
        if let Some(idx) = self
            .recently_deleted
            .iter()
            .position(|(ns, p)| ns == namespace && p == pod)
        {
            self.recently_deleted.remove(idx);
            true
        } else {
            false
        }
    }
}

pub(super) type PvcHelperRegistry = std::sync::Arc<std::sync::Mutex<PvcHelperState>>;

fn track_pvc_helper(registry: &PvcHelperRegistry, client: Client, namespace: &str, pod: &str) {
    let mut state = registry.lock().unwrap_or_else(|e| e.into_inner());
    if !state
        .active
        .iter()
        .any(|h| h.namespace == namespace && h.pod == pod)
    {
        state.active.push(TrackedPvcHelper {
            client,
            namespace: namespace.to_string(),
            pod: pod.to_string(),
            active_claims: HashSet::new(),
            pending_delete: false,
        });
    }
}

fn untrack_pvc_helper(registry: &PvcHelperRegistry, namespace: &str, pod: &str) {
    let mut state = registry.lock().unwrap_or_else(|e| e.into_inner());
    state
        .active
        .retain(|h| !(h.namespace == namespace && h.pod == pod));
}

fn helper_is_abandoned(registry: &PvcHelperRegistry, namespace: &str, pod: &str) -> bool {
    let state = registry.lock().unwrap_or_else(|e| e.into_inner());
    state
        .active
        .iter()
        .find(|h| h.namespace == namespace && h.pod == pod)
        .is_none_or(|h| h.pending_delete)
}

fn is_transient_kube_error(err: &kube::Error) -> bool {
    match err {
        kube::Error::Api(status) => matches!(status.code, 408 | 429 | 500 | 502 | 503 | 504),
        kube::Error::Service(_) | kube::Error::HyperError(_) => true,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PvcIntent {
    Browse,
    Shell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Local,
    Remote,
}

pub struct PvcExplore {
    pub active: bool,
    pub claim: String,
    pub namespace: String,
    pub mount: Option<Mount>,
    pub intent: PvcIntent,
    pub remote_path: String,
    pub remote: Vec<Entry>,
    pub remote_state: ListState,
    pub remote_error: Option<String>,
    pub loading: bool,
    pub local_truncated: bool,
    pub truncated: bool,
    displayed_path: String,
    pub local_path: PathBuf,
    pub local: Vec<Entry>,
    pub local_state: ListState,
    pub local_error: Option<String>,
    pub focus: Pane,
    pub(super) shell_pending: bool,
    want_select: Option<String>,
    pub run: u64,
    pub(super) recovery: Option<RecoveryState>,
    listed: bool,
}

pub(super) struct RecoveryState {
    pub error: String,
    pub original: Mount,
    candidates: std::collections::VecDeque<Mount>,
    helper: Option<Result<pvc::HelperOptions, String>>,
}

impl Default for PvcExplore {
    fn default() -> Self {
        Self {
            active: false,
            claim: String::new(),
            namespace: String::new(),
            mount: None,
            intent: PvcIntent::Browse,
            remote_path: String::new(),
            remote: Vec::new(),
            remote_state: ListState::default(),
            remote_error: None,
            loading: false,
            truncated: false,
            local_truncated: false,
            displayed_path: String::new(),
            want_select: None,
            local_path: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            local: Vec::new(),
            local_state: ListState::default(),
            local_error: None,
            focus: Pane::Remote,
            shell_pending: false,
            run: 0,
            recovery: None,
            listed: false,
        }
    }
}

impl PvcExplore {
    pub fn root(&self) -> &str {
        self.mount.as_ref().map(|m| m.path.as_str()).unwrap_or("/")
    }

    pub fn current_dir(&self) -> &str {
        if self.displayed_path.is_empty() {
            &self.remote_path
        } else {
            &self.displayed_path
        }
    }

    pub fn selected_remote(&self) -> Option<&Entry> {
        self.remote.get(self.remote_state.selected()?)
    }

    pub fn selected_local(&self) -> Option<&Entry> {
        self.local.get(self.local_state.selected()?)
    }

    fn reselect(state: &mut ListState, entries: &[Entry], previous: Option<&str>) {
        let at = state.selected().filter(|i| {
            entries
                .get(*i)
                .is_some_and(|e| Some(e.name.as_str()) == previous)
        });
        let index = at
            .or_else(|| previous.and_then(|name| entries.iter().position(|e| e.name == name)))
            .or(if entries.is_empty() { None } else { Some(0) });
        state.select(index);
    }
}

impl App {
    pub(super) fn open_pvc_explore(&mut self) {
        self.start_pvc(PvcIntent::Browse);
    }

    pub(super) fn request_pvc_shell(&mut self) {
        if self.deny_readonly() {
            return;
        }
        self.start_pvc(PvcIntent::Shell);
    }

    fn start_pvc(&mut self, intent: PvcIntent) {
        if self.kind_plural != "persistentvolumeclaims" {
            self.flash_warn("PVC explore only works on persistentvolumeclaims");
            return;
        }
        let Some(obj) = self.selected_ref() else {
            self.flash_warn("no PVC selected");
            return;
        };
        let claim = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        if ns.is_empty() {
            self.flash_warn("PVC has no namespace");
            return;
        }
        let phase = obj
            .data
            .get("status")
            .and_then(|s| s.get("phase"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !phase.is_empty() && phase != "Bound" {
            self.flash_warn(&format!(
                "{claim} is {phase}, not Bound — nothing to browse"
            ));
            return;
        }
        // A block claim is a raw device, not a filesystem: no pod mounts it at
        // a path, and a helper pod asking for one would sit in
        // ContainerCreating until it timed out.
        if obj
            .data
            .get("spec")
            .and_then(|s| s.get("volumeMode"))
            .and_then(Value::as_str)
            == Some("Block")
        {
            self.flash_warn(&format!(
                "{claim} is a block volume — it has no filesystem to browse"
            ));
            return;
        }
        self.leave_pvc_explore();
        self.pvc.claim = claim.clone();
        self.pvc.namespace = ns.clone();
        self.pvc.intent = intent;
        self.pvc.mount = None;
        self.spawn_pvc_resolve(ns, claim);
    }

    fn spawn_pvc_resolve(&mut self, ns: String, claim: String) {
        self.pvc.run += 1;
        let run = self.pvc.run;
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let status = self.claim_status(format!("finding a pod that mounts {claim}…"));
        let context = self.cluster.context.clone();
        tokio::spawn(async move {
            let pods: Api<DynamicObject> = Api::namespaced_with(client, &ns, &pod_resource());
            let result = match pods.list(&ListParams::default()).await {
                Ok(list) => Ok(pvc::find_mount(&list.items, &claim)),
                Err(e) => Err(format!("listing pods in {ns}: {e}")),
            };
            let _ = tx
                .send(Msg::PvcTarget {
                    generation: genr,
                    run,
                    namespace: ns,
                    context,
                    claim: status,
                    result,
                })
                .await;
        });
    }

    pub(super) fn handle_pvc_target(
        &mut self,
        run: u64,
        namespace: String,
        status: StatusClaim,
        result: Result<Option<Mount>, String>,
    ) {
        if run != self.pvc.run {
            if let Ok(Some(mount)) = result {
                self.delete_helper(namespace, mount);
            }
            self.clear_claimed_status(status);
            return;
        }
        match result {
            Err(e) => {
                self.set_claimed_status(status, e.clone(), true);
                if self.pvc.recovery.is_some() {
                    self.pvc_recovery_error(&e);
                }
            }
            Ok(Some(mount)) => {
                self.clear_claimed_status(status);
                self.enter_pvc_target(namespace, mount);
            }
            Ok(None) => {
                self.clear_claimed_status(status);
                self.offer_pvc_helper();
            }
        }
    }

    fn enter_pvc_target(&mut self, namespace: String, mount: Mount) {
        let intent = self.pvc.intent;
        let over_table = matches!(
            self.mode,
            Mode::Table | Mode::Command | Mode::Help | Mode::Filter
        );
        let moved_on =
            !self.pvc.active && (!over_table || self.kind_plural != "persistentvolumeclaims");
        if moved_on {
            self.delete_helper(namespace, mount);
            self.pvc.shell_pending = false;
            self.flash_warn(&format!(
                "{} is ready, but you've moved on — press x on it again",
                self.pvc.claim
            ));
            return;
        }
        if mount.helper {
            track_pvc_helper(
                &self.pvc_helpers,
                self.cluster.client.clone(),
                &namespace,
                &mount.pod,
            );
        }
        let path = mount.path.clone();
        self.pvc.mount = Some(mount);
        match intent {
            PvcIntent::Shell => {
                self.pvc.shell_pending = true;
                if !self.pvc_shell_at(&path) {
                    self.after_suspend();
                }
            }
            PvcIntent::Browse => {
                if !self.pvc.active {
                    self.set_return_mode();
                }
                self.pvc.active = true;
                self.pvc.focus = Pane::Remote;
                self.pvc.displayed_path = path.clone();
                self.pvc.remote.clear();
                self.pvc.remote_error = self.pvc.recovery.as_ref().map(|r| r.error.clone());
                self.pvc.truncated = false;
                self.mode = Mode::PvcExplore;
                self.reload_local();
                self.open_remote_dir(path, None);
            }
        }
    }

    fn offer_pvc_helper(&mut self) {
        if self.readonly {
            self.flash_warn(&format!(
                "browsing {} needs a helper pod, which read-only mode blocks",
                self.pvc.claim
            ));
            return;
        }
        let ns = self.pvc.namespace.clone();
        let claim = self.pvc.claim.clone();
        if self.pvc.intent == PvcIntent::Shell
            && self.guard_denies("shell", "pods", &[(String::from("*"), ns.clone())])
        {
            self.flash_warn(&format!(
                "blocked by guardrail: shell pods — not creating a helper pod for {claim}"
            ));
            return;
        }
        let targets = [(claim.clone(), ns.clone())];
        let Some(level) = self.guard(
            "pvc-explore",
            "persistentvolumeclaims",
            &targets,
            ConfirmLevel::Plain,
        ) else {
            return;
        };
        let image = self.pvc_cfg.image.clone();
        let label = if let Some(recovery) = &self.pvc.recovery {
            format!(
                "{}\n\nBrowse with helper pod? Create a temporary {image} pod in {ns} for {claim}.",
                recovery.error
            )
        } else {
            format!("Nothing mounts {claim}. Create a temporary {image} pod in {ns} to mount it?")
        };
        self.begin_guarded(
            ConfirmAction::PvcHelper {
                ns,
                claim: claim.clone(),
                intent: self.pvc.intent,
            },
            label,
            level,
            claim,
        );
    }

    pub(super) fn create_pvc_helper(&mut self, ns: String, claim: String, intent: PvcIntent) {
        if self.deny_readonly()
            || self
                .guard(
                    "pvc-explore",
                    "persistentvolumeclaims",
                    &[(claim.clone(), ns.clone())],
                    ConfirmLevel::None,
                )
                .is_none()
        {
            if self.pvc.recovery.is_some() {
                let reason = self.flash.clone();
                self.pvc_recovery_error(&reason);
            }
            return;
        }
        self.pvc.intent = intent;
        self.pvc.run += 1;
        let run = self.pvc.run;
        let ttl = self.pvc_ttl_secs();
        let mut manifest =
            pvc::helper_pod(&claim, &self.pvc_cfg.image, ttl, self.pvc_cfg.resources());
        let original = self.pvc.recovery.as_ref().map(|r| r.original.clone());
        self.note_action("pvc-explore helper pod", format!("{claim} in {ns}"));
        let status = self.claim_status(format!("starting a helper pod for {claim}…"));
        let context = self.cluster.context.clone();
        let client = self.cluster.client.clone();
        let tracked = self.pvc_helpers.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let result = async {
                let options = match original {
                    Some(original) => {
                        load_recovery_plan(client.clone(), &ns, &claim, &original)
                            .await?
                            .helper?
                    }
                    None => load_claim_helper_options(client.clone(), &ns, &claim).await?,
                };
                pvc::apply_helper_options(&mut manifest, &options);
                start_helper(client, &ns, manifest, tracked).await
            }
            .await;
            let _ = tx
                .send(Msg::PvcTarget {
                    generation: genr,
                    run,
                    namespace: ns,
                    context,
                    claim: status,
                    result: result.map(Some),
                })
                .await;
        });
    }

    fn start_pvc_recovery(&mut self, error: String) {
        let Some(original) = self.pvc.mount.clone() else {
            return;
        };
        self.pvc.remote_error = Some(error.clone());
        self.pvc.loading = true;
        self.pvc.recovery = Some(RecoveryState {
            error,
            original: original.clone(),
            candidates: Default::default(),
            helper: None,
        });
        self.pvc.run += 1;
        let run = self.pvc.run;
        let generation = self.generation;
        let client = self.cluster.client.clone();
        let namespace = self.pvc.namespace.clone();
        let claim = self.pvc.claim.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = load_recovery_plan(client, &namespace, &claim, &original).await;
            let _ = tx
                .send(Msg::PvcRecovery {
                    generation,
                    run,
                    result,
                })
                .await;
        });
    }

    pub(super) fn handle_pvc_recovery(
        &mut self,
        run: u64,
        result: Result<pvc::RecoveryPlan, String>,
    ) {
        if run != self.pvc.run || !self.pvc.active {
            return;
        }
        self.pvc.loading = false;
        if self.mode != Mode::PvcExplore {
            self.pvc_recovery_error("Recovery canceled because another view or dialog is open.");
            return;
        }
        match result {
            Ok(plan) => {
                let Some(recovery) = &mut self.pvc.recovery else {
                    return;
                };
                recovery.candidates = plan.candidates.into();
                recovery.helper = Some(plan.helper);
                self.next_pvc_candidate();
            }
            Err(error) => self.pvc_recovery_error(&error),
        }
    }

    fn next_pvc_candidate(&mut self) {
        let Some(recovery) = &mut self.pvc.recovery else {
            return;
        };
        if let Some(mount) = recovery.candidates.pop_front() {
            self.enter_pvc_target(self.pvc.namespace.clone(), mount);
            return;
        }
        let helper = recovery.helper.take();
        self.pvc.loading = false;
        match helper {
            Some(Ok(_)) => {
                self.offer_pvc_helper();
                if self.mode == Mode::PvcExplore {
                    let reason = self.flash.clone();
                    self.pvc_recovery_error(&reason);
                }
            }
            Some(Err(error)) => self.pvc_recovery_error(&error),
            None => self.pvc_recovery_error(
                "No further recovery targets are available. Reopen the claim to retry.",
            ),
        }
    }

    fn pvc_recovery_error(&mut self, reason: &str) {
        let message = match &self.pvc.recovery {
            Some(recovery) => format!("{}\n\n{reason}", recovery.error),
            None => reason.to_owned(),
        };
        self.pvc.loading = false;
        self.pvc.remote_error = Some(message.clone());
        self.flash_warn(&message);
    }

    fn pvc_ttl_secs(&self) -> u64 {
        crate::providers::parse_lookback(&self.pvc_cfg.ttl)
            .ok()
            .and_then(|s| u64::try_from(s).ok())
            .filter(|s| *s > 0)
            .unwrap_or(crate::config::PVC_DEFAULT_TTL_SECS)
    }

    fn open_remote_dir(&mut self, path: String, select: Option<String>) {
        self.pvc.run += 1;
        let run = self.pvc.run;
        self.pvc.want_select = select;
        self.pvc.remote_path = path.clone();
        self.pvc.loading = true;
        let Some((argv, nonce)) = self.pvc_list_argv(&path) else {
            self.pvc.loading = false;
            return;
        };
        let tx = self.tx.clone();
        let genr = self.generation;
        tokio::spawn(async move {
            let result = run_listing(&argv, &nonce).await;
            let _ = tx
                .send(Msg::PvcListing {
                    generation: genr,
                    run,
                    path,
                    result,
                })
                .await;
        });
    }

    pub(super) fn handle_pvc_listing(
        &mut self,
        run: u64,
        path: String,
        result: crate::store::PvcListingResult,
    ) {
        if run != self.pvc.run || !self.pvc.active {
            return;
        }
        self.pvc.loading = false;
        self.pvc.remote_path = path.clone();
        match result {
            Ok((listing, warn)) => {
                self.pvc.listed = true;
                self.pvc.recovery = None;
                self.pvc.truncated = listing.truncated;
                let keep = self.pvc.want_select.take().or_else(|| {
                    (self.pvc.displayed_path == self.pvc.remote_path)
                        .then(|| self.pvc.selected_remote().map(|e| e.name.clone()))
                        .flatten()
                });
                self.pvc.remote = listing.entries;
                self.pvc.remote_error = None;
                self.pvc.displayed_path = self.pvc.remote_path.clone();
                PvcExplore::reselect(
                    &mut self.pvc.remote_state,
                    &self.pvc.remote,
                    keep.as_deref(),
                );
                if let Some(w) = warn {
                    self.flash_warn(&w);
                }
            }
            Err(e) => {
                if !self.pvc.listed
                    && self.mode == Mode::PvcExplore
                    && self
                        .pvc
                        .mount
                        .as_ref()
                        .is_some_and(|m| !m.helper && path == m.path)
                    && pvc::missing_listing_tools(&e)
                {
                    if self.pvc.recovery.is_some() {
                        self.next_pvc_candidate();
                    } else {
                        self.start_pvc_recovery(e);
                    }
                    return;
                }
                if self.pvc.recovery.is_some() {
                    self.pvc_recovery_error(&e);
                    return;
                }
                self.pvc.remote_path = self.pvc.displayed_path.clone();
                self.pvc.want_select = None;
                if self.pvc.remote.is_empty() && self.pvc.displayed_path == path {
                    self.pvc.remote_error = Some(e.clone());
                }
                self.flash_warn(&e);
            }
        }
    }

    fn reload_local(&mut self) {
        let keep = self.pvc.selected_local().map(|e| e.name.clone());
        self.reload_local_selecting(keep);
    }

    fn reload_local_selecting(&mut self, keep: Option<String>) {
        match pvc::read_local(&self.pvc.local_path) {
            Ok((entries, truncated)) => {
                self.pvc.local = entries;
                self.pvc.local_truncated = truncated;
                self.pvc.local_error = None;
                PvcExplore::reselect(&mut self.pvc.local_state, &self.pvc.local, keep.as_deref());
            }
            Err(e) => {
                self.pvc.local.clear();
                self.pvc.local_state.select(None);
                self.pvc.local_error = Some(e);
            }
        }
    }

    fn pvc_list_argv(&self, path: &str) -> Option<(Vec<String>, String)> {
        let mount = self.pvc.mount.as_ref()?;
        let probe = pvc::list_probe(&mount.path);
        let mut argv = self.exec_prefix(
            &self.pvc.namespace,
            &mount.pod,
            Some(mount.container.as_str()),
            false,
        );
        argv.extend([
            "sh".into(),
            "-c".into(),
            probe.script,
            // `$0`, then the path as `$1`: never spliced into the script.
            "sh".into(),
            path.to_string(),
            probe.root,
        ]);
        Some((argv, probe.nonce))
    }

    fn pvc_shell_at(&mut self, path: &str) -> bool {
        let Some(mount) = self.pvc.mount.clone() else {
            return false;
        };
        let ns = self.pvc.namespace.clone();
        let targets = [(mount.pod.clone(), ns.clone())];
        let Some(level) = self.guard("shell", "pods", &targets, ConfirmLevel::None) else {
            return false;
        };
        let label = format!("Shell into {} via {}?", self.pvc.claim, mount.pod);
        let hint = mount.pod.clone();
        self.begin_guarded(
            ConfirmAction::PvcShell {
                ns,
                pod: mount.pod,
                container: mount.container,
                path: path.to_string(),
                claim: self.pvc.claim.clone(),
            },
            label,
            level,
            hint,
        );
        true
    }

    pub(super) fn do_pvc_shell(
        &mut self,
        ns: String,
        pod: String,
        container: String,
        path: String,
        claim: String,
    ) {
        self.note_action("pvc shell", format!("{claim} in {ns}"));
        let mut argv = self.kubectl_base();
        argv.extend([
            "exec".into(),
            "-it".into(),
            "-n".into(),
            ns,
            pod,
            "-c".into(),
            container,
            "--".into(),
            "sh".into(),
            "-c".into(),
            // A path that has gone away silently drops the shell at the
            // container's WORKDIR, which is not where the user asked to be.
            // The message names no path: after the suspend this goes to a
            // real terminal, and both the path and `$PWD` are volume-derived
            // text that has not been through any escaping.
            format!(
                "cd -- \"$1\" 2>/dev/null || \
                 echo 'sofka: that directory is gone; starting where the container does' >&2\n\
                 {SHELL_FALLBACK}"
            ),
            "sh".into(),
            path,
        ]);
        self.pending = Some(Suspend::Shell(argv));
    }

    pub(super) fn pvc_shell_cancelled(&mut self) {
        self.after_suspend();
    }

    fn copy_across(&mut self) {
        match self.pvc.focus {
            Pane::Remote => self.pvc_download(),
            Pane::Local => self.pvc_upload(),
        }
    }

    fn pvc_download(&mut self) {
        let Some(entry) = self.pvc.selected_remote().cloned() else {
            self.flash_warn("nothing selected to download");
            return;
        };
        if entry.kind == pvc::EntryKind::Link {
            self.flash_warn(&format!(
                "refusing to download symlink {} — navigate to its target instead",
                entry.name
            ));
            return;
        }
        let Some(mount) = self.pvc.mount.clone() else {
            return;
        };
        let src = pvc::join_path(self.pvc.current_dir(), &entry.name);
        let dest = self.pvc.local_path.join(&entry.name);
        let ns = self.pvc.namespace.clone();
        let dest = dest.to_string_lossy().into_owned();
        if !self.transferable(&entry, &src, &dest) {
            return;
        }
        if std::fs::symlink_metadata(&dest).is_ok() {
            self.confirm_return = Mode::PvcExplore;
            self.confirm_label = format!("{dest} already exists. Overwrite it?");
            self.arm_confirm(ConfirmAction::Transfer {
                ns,
                pod: mount.pod,
                container: Some(mount.container),
                direction: TransferDirection::Download,
                src,
                dest,
            });
            self.mode = Mode::Confirm;
            return;
        }
        self.start_transfer(
            ns,
            mount.pod,
            Some(mount.container),
            TransferDirection::Download,
            src,
            dest,
        );
    }

    fn pvc_upload(&mut self) {
        let Some(entry) = self.pvc.selected_local().cloned() else {
            self.flash_warn("nothing selected to upload");
            return;
        };
        let Some(mount) = self.pvc.mount.clone() else {
            return;
        };
        if mount.read_only {
            self.flash_warn(&format!(
                "{} is mounted read-only in {} — uploads would fail",
                self.pvc.claim, mount.pod
            ));
            return;
        }
        if self.deny_readonly() {
            return;
        }
        let src = self.pvc.local_path.join(&entry.name);
        let dest = pvc::join_path(self.pvc.current_dir(), &entry.name);
        let src = src.to_string_lossy().into_owned();
        if !self.transferable(&entry, &src, &dest) {
            return;
        }
        let existing_remote = self.pvc.remote.iter().find(|e| e.name == entry.name);
        if existing_remote.is_some_and(|e| e.kind == pvc::EntryKind::Link) {
            self.flash_warn(&format!(
                "refusing to upload over remote symlink {}",
                entry.name
            ));
            return;
        }
        let overwrite = existing_remote.is_some();
        let base_level = if overwrite {
            ConfirmLevel::Plain
        } else {
            ConfirmLevel::None
        };
        let claim = self.pvc.claim.clone();
        let ns = self.pvc.namespace.clone();
        let targets = [(claim.clone(), ns.clone())];
        let Some(pod_level) = self.guard(
            "transfer",
            "pods",
            &[(mount.pod.clone(), ns.clone())],
            base_level,
        ) else {
            return;
        };
        let Some(level) = self.guard("pvc-upload", "persistentvolumeclaims", &targets, pod_level)
        else {
            return;
        };
        let label = if overwrite {
            format!("{dest} already exists on {claim}. Overwrite it with {src}?")
        } else {
            format!("Upload {src} into {claim}:{dest}?")
        };
        self.begin_guarded(
            ConfirmAction::Transfer {
                ns,
                pod: mount.pod,
                container: Some(mount.container),
                direction: TransferDirection::Upload,
                src,
                dest,
            },
            label,
            level,
            claim,
        );
    }

    // Whether `kubectl cp` can address this entry at all, flashing why not.
    // `cp` splits each argument on the first `:` to separate pod from path,
    // so a name containing one is unaddressable however it is quoted — and a
    // name that lost bytes to lossy UTF-8 decoding no longer names anything.
    fn transferable(&mut self, entry: &Entry, src: &str, dest: &str) -> bool {
        if !entry.has_valid_utf8_name() {
            self.flash_warn(&format!(
                "{} is not valid UTF-8 — sofka cannot address it",
                entry.name
            ));
            return false;
        }
        if let Some(bad) = [src, dest].into_iter().find(|p| p.contains(':')) {
            self.flash_warn(&format!(
                "kubectl cp cannot address {bad:?} — a ':' separates pod from path"
            ));
            return false;
        }
        true
    }

    pub(super) fn refresh_pvc_panes(&mut self) {
        if !self.pvc.active {
            return;
        }
        self.reload_local();
        let path = self.pvc.current_dir().to_string();
        self.open_remote_dir(path, None);
    }

    pub fn after_suspend(&mut self) {
        self.finish_yaml_edit();
        self.finish_secret_edit();
        self.finish_config_edit();
        if std::mem::take(&mut self.reload_after_suspend) {
            self.reload_document();
        }
        if !std::mem::take(&mut self.pvc.shell_pending) || self.pvc.active {
            return;
        }
        self.cleanup_pvc_helper();
        self.pvc.mount = None;
    }

    pub(super) fn close_pvc_explore(&mut self) {
        self.leave_pvc_explore();
        self.mode = self.return_mode;
        if self.return_mode == Mode::Table {
            self.restore_selection();
        }
    }

    pub(super) fn leave_pvc_explore(&mut self) {
        self.cleanup_pvc_helper();
        self.pvc.active = false;
        self.pvc.mount = None;
        self.pvc.shell_pending = false;
        self.pvc.loading = false;
        self.pvc.remote.clear();
        self.pvc.local.clear();
        self.pvc.remote_path.clear();
        self.pvc.displayed_path.clear();
        self.pvc.want_select = None;
        self.pvc.recovery = None;
        self.pvc.listed = false;
    }

    pub(super) fn acquire_pvc_helper_transfer(&self, ns: &str, pod: &str, claim: StatusClaim) {
        let mut state = self.pvc_helpers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(helper) = state
            .active
            .iter_mut()
            .find(|h| h.namespace == ns && h.pod == pod)
        {
            helper.active_claims.insert(claim);
        }
    }

    pub(super) fn release_pvc_helper_transfer(&mut self, claim: StatusClaim) {
        let ready_to_delete: Vec<(Client, String, String)> = {
            let mut state = self.pvc_helpers.lock().unwrap_or_else(|e| e.into_inner());
            for helper in state.active.iter_mut() {
                helper.active_claims.remove(&claim);
            }
            let mut due = Vec::new();
            state.active.retain(|h| {
                if h.pending_delete && h.active_claims.is_empty() {
                    due.push((h.client.clone(), h.namespace.clone(), h.pod.clone()));
                    false
                } else {
                    true
                }
            });
            for (_, ns, pod) in &due {
                state.note_deleted(ns, pod);
            }
            due
        };
        for (client, ns, pod) in ready_to_delete {
            self.spawn_delete_helper(client, ns, pod);
        }
    }

    pub(super) fn cleanup_pvc_helper(&mut self) {
        if let Some(mount) = self.pvc.mount.take() {
            if mount.helper {
                let ns = self.pvc.namespace.clone();
                self.delete_helper(ns, mount);
            } else {
                self.pvc.mount = Some(mount);
            }
        }
        let due: Vec<(Client, String, String)> = {
            let mut state = self.pvc_helpers.lock().unwrap_or_else(|e| e.into_inner());
            let mut due = Vec::new();
            for h in state.active.iter_mut() {
                h.pending_delete = true;
            }
            state.active.retain(|h| {
                if h.pending_delete && h.active_claims.is_empty() {
                    due.push((h.client.clone(), h.namespace.clone(), h.pod.clone()));
                    false
                } else {
                    true
                }
            });
            for (_, ns, pod) in &due {
                state.note_deleted(ns, pod);
            }
            due
        };
        for (client, ns, pod) in due {
            self.spawn_delete_helper(client, ns, pod);
        }
    }

    pub(super) fn discard_pvc_target(
        &mut self,
        namespace: String,
        context: String,
        result: Result<Option<Mount>, String>,
    ) {
        let Ok(Some(mount)) = result else {
            return;
        };
        if !mount.helper {
            return;
        }
        if self.delete_tracked_helper(&namespace, &mount.pod) {
            return;
        }
        if self
            .pvc_helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_deleted(&namespace, &mount.pod)
        {
            return;
        }
        if context != self.cluster.context {
            self.flash_warn(&format!(
                "a PVC helper pod was left in {context}/{namespace} — :ctx back and :pvc-clean to remove it now"
            ));
            return;
        }
        self.delete_helper(namespace, mount);
    }

    fn delete_tracked_helper(&mut self, ns: &str, pod: &str) -> bool {
        let found = {
            let mut state = self.pvc_helpers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(idx) = state
                .active
                .iter()
                .position(|h| h.namespace == ns && h.pod == pod)
            {
                state.active[idx].pending_delete = true;
                if state.active[idx].active_claims.is_empty() {
                    let h = state.active.remove(idx);
                    state.note_deleted(&h.namespace, &h.pod);
                    Some(Some((h.client, h.namespace, h.pod)))
                } else {
                    Some(None)
                }
            } else {
                None
            }
        };
        match found {
            Some(Some((client, ns, pod))) => {
                self.spawn_delete_helper(client, ns, pod);
                true
            }
            Some(None) => true,
            None => false,
        }
    }

    fn delete_helper(&mut self, ns: String, mount: Mount) {
        if !mount.helper {
            return;
        }
        if self.delete_tracked_helper(&ns, &mount.pod) {
            return;
        }
        if self
            .pvc_helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_deleted(&ns, &mount.pod)
        {
            return;
        }
        let client = self.cluster.client.clone();
        self.spawn_delete_helper(client, ns, mount.pod);
    }

    fn spawn_delete_helper(&mut self, client: Client, ns: String, pod: String) {
        self.note_action("pvc-explore helper pod removed", format!("{pod} in {ns}"));
        tokio::spawn(async move {
            let pods: Api<Pod> = Api::namespaced(client, &ns);
            let _ = pods.delete(&pod, &DeleteParams::default()).await;
        });
    }

    pub async fn shutdown_pvc_helper(&mut self) {
        if let Some(mount) = self.pvc.mount.take()
            && mount.helper
        {
            track_pvc_helper(
                &self.pvc_helpers,
                self.cluster.client.clone(),
                &self.pvc.namespace,
                &mount.pod,
            );
        }
        let due: Vec<(Client, String, String)> = {
            let mut state = self.pvc_helpers.lock().unwrap_or_else(|e| e.into_inner());
            let mut due = Vec::new();
            for h in state.active.iter_mut() {
                h.pending_delete = true;
            }
            state.active.retain(|h| {
                if h.active_claims.is_empty() {
                    due.push((h.client.clone(), h.namespace.clone(), h.pod.clone()));
                    false
                } else {
                    true
                }
            });
            for (_, ns, pod) in &due {
                state.note_deleted(ns, pod);
            }
            due
        };
        for (client, ns, pod) in due {
            let pods: Api<Pod> = Api::namespaced(client, &ns);
            let _ = pods.delete(&pod, &DeleteParams::default()).await;
        }
    }

    pub(super) fn request_pvc_clean(&mut self) {
        if self.namespace_is_pattern() {
            self.flash_warn("select one namespace or all namespaces to clean PVC helpers");
            return;
        }
        if self.deny_readonly() {
            return;
        }
        let scope = self.pvc_clean_scope();
        let where_ = match &scope {
            Some(ns) => ns.clone(),
            None => "all namespaces".into(),
        };
        let targets = [(String::from("*"), scope.clone().unwrap_or_default())];
        let Some(level) = self.guard_scope(
            "pvc-explore",
            "persistentvolumeclaims",
            &targets,
            ConfirmLevel::Plain,
            scope.is_none(),
        ) else {
            return;
        };
        self.begin_guarded(
            ConfirmAction::PvcClean { scope },
            format!(
                "Delete every sofka PVC-explore helper pod in {where_}, including any another session is using?"
            ),
            level,
            where_,
        );
    }

    fn pvc_clean_scope(&self) -> Option<String> {
        (!self.namespace.is_empty()).then(|| self.namespace.clone())
    }

    pub(super) fn cleanup_pvc_helpers(&mut self, scope: Option<String>) {
        let where_ = scope.clone().unwrap_or_else(|| "all namespaces".into());
        self.note_action("pvc-clean", where_.clone());
        let status = self.claim_status(format!("cleaning up PVC helper pods in {where_}…"));
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let mut keep: HashSet<String> = self
            .pvc
            .mount
            .as_ref()
            .filter(|m| m.helper)
            .map(|m| m.pod.clone())
            .into_iter()
            .collect();
        {
            let state = self.pvc_helpers.lock().unwrap_or_else(|e| e.into_inner());
            for h in &state.active {
                if !h.active_claims.is_empty() {
                    keep.insert(h.pod.clone());
                }
            }
        }
        tokio::spawn(async move {
            let pods: Api<Pod> = match &scope {
                Some(ns) => Api::namespaced(client, ns),
                None => Api::all(client),
            };
            let selector = pvc::helper_selector();
            let mut deleted = 0usize;
            let mut failed = Vec::new();
            match pods.list(&ListParams::default().labels(&selector)).await {
                Ok(list) => {
                    for pod in list.items {
                        let Some(name) = pod.metadata.name.clone() else {
                            continue;
                        };
                        let names_a_claim = pod
                            .metadata
                            .annotations
                            .as_ref()
                            .is_some_and(|a| a.contains_key(HELPER_ANNOTATION));
                        if !name.starts_with(HELPER_PREFIX)
                            || !names_a_claim
                            || keep.contains(name.as_str())
                        {
                            continue;
                        }
                        let ns = pod.metadata.namespace.clone().unwrap_or_default();
                        let api: Api<Pod> = Api::namespaced(pods.clone().into_client(), &ns);
                        match api.delete(&name, &DeleteParams::default()).await {
                            Ok(_) => deleted += 1,
                            Err(e) => failed.push(format!("{ns}/{name}: {e}")),
                        }
                    }
                }
                Err(e) => failed.push(format!("listing pods in {where_}: {e}")),
            }
            let _ = tx
                .send(Msg::PvcHelpersCleaned {
                    generation: genr,
                    claim: status,
                    deleted,
                    failed,
                })
                .await;
        });
    }

    pub(super) fn key_pvc_explore(&mut self, key: KeyInput) {
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => self.close_pvc_explore(),
            (Some(Action::SwitchPane), _) => self.pvc.focus = self.other_pane(),
            (Some(Action::Left), _) => self.pvc.focus = Pane::Local,
            (Some(Action::Right), _) => self.pvc.focus = Pane::Remote,
            (Some(Action::Down), _) => self.step_pane(true),
            (Some(Action::Up), _) => self.step_pane(false),
            (Some(Action::First), _) => self.jump_pane(true),
            (Some(Action::Last), _) => self.jump_pane(false),
            (Some(Action::Accept), _) => self.descend_pane(),
            (Some(Action::Parent), _) => self.ascend_pane(),
            (Some(Action::Copy), _) => self.copy_across(),
            (Some(Action::Refresh), _) => self.refresh_pvc_panes(),
            (Some(Action::Shell), _) => self.pvc_shell_here(),
            _ => {}
        }
    }

    fn pvc_shell_here(&mut self) {
        if self.deny_readonly() {
            return;
        }
        let path = self.pvc.current_dir().to_string();
        self.pvc_shell_at(&path);
    }

    fn other_pane(&self) -> Pane {
        match self.pvc.focus {
            Pane::Local => Pane::Remote,
            Pane::Remote => Pane::Local,
        }
    }

    fn step_pane(&mut self, down: bool) {
        match self.pvc.focus {
            Pane::Local => {
                let len = self.pvc.local.len();
                list_step(&mut self.pvc.local_state, len, down);
            }
            Pane::Remote => {
                let len = self.pvc.remote.len();
                list_step(&mut self.pvc.remote_state, len, down);
            }
        }
    }

    fn jump_pane(&mut self, top: bool) {
        let (state, len) = match self.pvc.focus {
            Pane::Local => (&mut self.pvc.local_state, self.pvc.local.len()),
            Pane::Remote => (&mut self.pvc.remote_state, self.pvc.remote.len()),
        };
        if len > 0 {
            state.select(Some(if top { 0 } else { len - 1 }));
        }
    }

    fn descend_pane(&mut self) {
        match self.pvc.focus {
            Pane::Local => {
                let Some(entry) = self.pvc.selected_local().cloned() else {
                    return;
                };
                if entry.kind == crate::pvcexplore::EntryKind::File {
                    return;
                }
                let next = self.pvc.local_path.join(&entry.name);
                match pvc::read_local(&next) {
                    Ok((entries, truncated)) => {
                        self.pvc.local_path = next;
                        self.pvc.local = entries;
                        self.pvc.local_truncated = truncated;
                        self.pvc.local_error = None;
                        PvcExplore::reselect(&mut self.pvc.local_state, &self.pvc.local, None);
                    }
                    Err(why) => {
                        self.flash_warn(&why);
                    }
                }
            }
            Pane::Remote => {
                let Some(entry) = self.pvc.selected_remote().cloned() else {
                    return;
                };
                if entry.kind == crate::pvcexplore::EntryKind::File {
                    return;
                }
                if !entry.has_valid_utf8_name() {
                    self.flash_warn(&format!(
                        "{} is not valid UTF-8 — sofka cannot address it",
                        entry.name
                    ));
                    return;
                }
                let next = pvc::join_path(self.pvc.current_dir(), &entry.name);
                self.open_remote_dir(next, None);
            }
        }
    }

    fn ascend_pane(&mut self) {
        match self.pvc.focus {
            Pane::Local => {
                let Some(parent) = self.pvc.local_path.parent().map(PathBuf::from) else {
                    self.flash_warn("already at the filesystem root");
                    return;
                };
                let left = self
                    .pvc
                    .local_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                match pvc::read_local(&parent) {
                    Ok((entries, truncated)) => {
                        self.pvc.local_path = parent;
                        self.pvc.local = entries;
                        self.pvc.local_truncated = truncated;
                        self.pvc.local_error = None;
                        PvcExplore::reselect(
                            &mut self.pvc.local_state,
                            &self.pvc.local,
                            left.as_deref(),
                        );
                    }
                    Err(why) => {
                        self.flash_warn(&why);
                    }
                }
            }
            Pane::Remote => {
                let root = self.pvc.root().to_string();
                let here = self.pvc.current_dir().to_string();
                match pvc::parent_path(&here, &root) {
                    Some(parent) => {
                        let left = here
                            .trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .map(str::to_string)
                            .filter(|s| !s.is_empty());
                        self.open_remote_dir(parent, left);
                    }
                    None => self.flash_warn("already at the top of the volume"),
                }
            }
        }
    }
}

fn pod_resource() -> kube::discovery::ApiResource {
    kube::discovery::ApiResource::erase::<Pod>(&())
}

async fn load_recovery_plan(
    client: Client,
    ns: &str,
    claim: &str,
    original: &Mount,
) -> Result<pvc::RecoveryPlan, String> {
    let read = async {
        let pods: Api<DynamicObject> = Api::namespaced_with(client.clone(), ns, &pod_resource());
        let pods = pods
            .list(&ListParams::default())
            .await
            .map_err(|e| format!("Cannot list recovery pods: {e}"))?;
        let resource = kube::discovery::ApiResource::erase::<
            k8s_openapi::api::core::v1::PersistentVolumeClaim,
        >(&());
        let claims: Api<DynamicObject> = Api::namespaced_with(client, ns, &resource);
        let claim = claims
            .get(claim)
            .await
            .map_err(|e| format!("Cannot check volume access modes: {e}"))?;
        Ok(pvc::recovery_plan(&pods.items, &claim, original))
    };
    tokio::time::timeout(LIST_TIMEOUT, read)
        .await
        .map_err(|_| "Recovery checks timed out.".to_owned())?
}

async fn load_claim_helper_options(
    client: Client,
    ns: &str,
    claim: &str,
) -> Result<pvc::HelperOptions, String> {
    let read = async {
        let pods: Api<DynamicObject> = Api::namespaced_with(client.clone(), ns, &pod_resource());
        let pods = pods
            .list(&ListParams::default())
            .await
            .map_err(|e| format!("Cannot list pods for volume check: {e}"))?;
        let resource = kube::discovery::ApiResource::erase::<
            k8s_openapi::api::core::v1::PersistentVolumeClaim,
        >(&());
        let claims: Api<DynamicObject> = Api::namespaced_with(client, ns, &resource);
        let claim = claims
            .get(claim)
            .await
            .map_err(|e| format!("Cannot check volume access modes: {e}"))?;
        pvc::helper_options_for_claim(&pods.items, &claim, "", false)
    };
    tokio::time::timeout(LIST_TIMEOUT, read)
        .await
        .map_err(|_| "Volume access-mode check timed out.".to_owned())?
}

async fn start_helper(
    client: Client,
    ns: &str,
    manifest: Value,
    tracked: PvcHelperRegistry,
) -> Result<Mount, String> {
    let spec: Pod = serde_json::from_value(manifest).map_err(|e| e.to_string())?;
    let volume_mount = spec
        .spec
        .as_ref()
        .and_then(|s| s.containers.first())
        .and_then(|c| c.volume_mounts.as_ref())
        .and_then(|m| m.first());
    let read_only = volume_mount.and_then(|m| m.read_only).unwrap_or(false);
    let sub_path = match volume_mount
        .and_then(|m| m.sub_path.as_deref())
        .filter(|s| !s.is_empty())
    {
        Some(s) => pvc::SubPath::Fixed(s.to_owned()),
        None => pvc::SubPath::WholeVolume,
    };
    let pods: Api<Pod> = Api::namespaced(client.clone(), ns);
    let created = pods
        .create(&PostParams::default(), &spec)
        .await
        .map_err(|e| format!("creating helper pod: {e}"))?;
    let name = created.metadata.name.clone().unwrap_or_default();
    track_pvc_helper(&tracked, client, ns, &name);

    let deadline = tokio::time::Instant::now() + HELPER_READY_TIMEOUT;
    loop {
        if helper_is_abandoned(&tracked, ns, &name) {
            untrack_pvc_helper(&tracked, ns, &name);
            let _ = pods.delete(&name, &DeleteParams::default()).await;
            return Err(format!("helper pod {name} cancelled"));
        }
        match pods.get(&name).await {
            Ok(pod) => match pod.status.as_ref().and_then(|s| s.phase.as_deref()) {
                Some("Running") => {
                    return Ok(Mount {
                        pod: name,
                        container: "explore".into(),
                        path: HELPER_MOUNT.into(),
                        sub_path,
                        read_only,
                        helper: true,
                    });
                }
                Some(phase @ ("Failed" | "Succeeded")) => {
                    let reason = pod
                        .status
                        .as_ref()
                        .and_then(|s| s.reason.clone())
                        .unwrap_or_else(|| phase.to_string());
                    untrack_pvc_helper(&tracked, ns, &name);
                    let _ = pods.delete(&name, &DeleteParams::default()).await;
                    return Err(format!("helper pod {name}: {reason}"));
                }
                _ => {}
            },
            Err(e) if is_transient_kube_error(&e) && tokio::time::Instant::now() < deadline => {}
            Err(e) => {
                untrack_pvc_helper(&tracked, ns, &name);
                let _ = pods.delete(&name, &DeleteParams::default()).await;
                return Err(format!("waiting for helper pod {name}: {e}"));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            untrack_pvc_helper(&tracked, ns, &name);
            let _ = pods.delete(&name, &DeleteParams::default()).await;
            return Err(format!(
                "helper pod {name} did not start within {}s (image pull? unschedulable claim?)",
                HELPER_READY_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(HELPER_POLL).await;
    }
}

async fn run_listing(argv: &[String], nonce: &str) -> crate::store::PvcListingResult {
    let run = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(LIST_TIMEOUT, run).await {
        Err(_) => {
            return Err(format!(
                "listing timed out after {}s",
                LIST_TIMEOUT.as_secs()
            ));
        }
        Ok(r) => r.map_err(|e| format!("kubectl exec failed to start: {e}"))?,
    };
    pvc::interpret_listing(
        nonce,
        out.status.code(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    )
}
