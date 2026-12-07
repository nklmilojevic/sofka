use super::*;

const DEFAULT_RESOURCES: [&str; 9] = [
    "pods",
    "services",
    "deployments",
    "statefulsets",
    "daemonsets",
    "secrets",
    "configmaps",
    "ingresses",
    "persistentvolumeclaims",
];

impl App {
    pub(super) fn try_workspace_key(&mut self, key: KeyEvent) -> bool {
        let Some(ws) = self
            .workspaces
            .iter()
            .find(|w| {
                w.key
                    .as_deref()
                    .and_then(|k| crate::keys::KeyChord::parse(k).ok())
                    .is_some_and(|chord| chord.matches(&key))
            })
            .cloned()
        else {
            return false;
        };
        self.open_workspace(ws);
        true
    }

    pub(super) fn open_workspace_named(&mut self, name: &str) -> bool {
        let Some(ws) = self.workspaces.iter().find(|w| w.name == name).cloned() else {
            return false;
        };
        self.open_workspace(ws);
        true
    }

    pub(super) fn open_workspace(&mut self, ws: crate::config::Workspace) {
        if ws.views.is_empty() {
            self.flash_warn(&format!("workspace '{}' has no views", ws.name));
            return;
        }
        if let Some(ctx) = ws.context.clone()
            && ctx != self.cluster.context
        {
            self.switch_context(ctx);
            self.pending_switch = Some(PendingSwitchDestination::Workspace(ws));
            return;
        }
        self.start_workspace(ws);
    }

    pub(super) fn start_workspace(&mut self, ws: crate::config::Workspace) {
        self.active_workspace = Some(ActiveWorkspace {
            name: ws.name,
            views: ws.views,
            index: 0,
        });
        self.apply_active_view();
    }

    pub(super) fn cycle_views(&mut self, forward: bool) -> bool {
        let Some(ws) = &self.active_workspace else {
            return self.cycle_default_resources(forward);
        };
        let len = ws.views.len();
        if len == 0 {
            return false;
        }
        let next = if forward {
            (ws.index + 1) % len
        } else {
            (ws.index + len - 1) % len
        };
        if let Some(ws) = self.active_workspace.as_mut() {
            ws.index = next;
        }
        self.apply_active_view();
        true
    }

    fn cycle_default_resources(&mut self, forward: bool) -> bool {
        let len = DEFAULT_RESOURCES.len();
        let current = DEFAULT_RESOURCES
            .iter()
            .position(|resource| *resource == self.kind_plural)
            .unwrap_or(if forward { len - 1 } else { 0 });
        for offset in 1..=len {
            let index = if forward {
                (current + offset) % len
            } else {
                (current + len - offset) % len
            };
            let resource = DEFAULT_RESOURCES[index];
            if self.cluster.resolve(resource).is_some() {
                let back = self.argocd_return.take();
                self.switch_kind(resource);
                self.argocd_return = back;
                return true;
            }
        }
        false
    }

    fn apply_active_view(&mut self) {
        let Some(ws) = &self.active_workspace else {
            return;
        };
        let Some(view) = ws.views.get(ws.index) else {
            return;
        };
        let (name, i, n, vname) = (
            ws.name.clone(),
            ws.index + 1,
            ws.views.len(),
            view.name.clone(),
        );
        let bookmark = view.as_bookmark();
        if self.apply_bookmark_local(bookmark) {
            self.flash = format!("workspace {name} [{i}/{n}]: {vname}");
            self.flash_err = false;
        }
    }
}
