use super::*;

pub(crate) const VIEW: &str = "workloads";

pub(super) const NAMES: &[&str] = &["workloads", "workload", "wk"];

const KINDS: &[(&str, &str, &str)] = &[
    ("apps", "Deployment", "deployments"),
    ("apps", "StatefulSet", "statefulsets"),
    ("apps", "DaemonSet", "daemonsets"),
    ("batch", "CronJob", "cronjobs"),
    ("batch", "Job", "jobs"),
    ("", "Pod", "pods"),
];

const LISTED_OWNERS: &[&str] = &["ReplicaSet", "StatefulSet", "DaemonSet", "Job", "CronJob"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkloadsView {
    pub show_owned: bool,
}

fn identity() -> Kind {
    Kind {
        ar: ApiResource {
            group: String::new(),
            version: "v1".into(),
            api_version: "v1".into(),
            kind: "Workload".into(),
            plural: VIEW.into(),
        },
        namespaced: true,
        scalable: false,
    }
}

pub(super) fn group_plural(obj: &DynamicObject) -> Option<(&'static str, &'static str)> {
    let kind = obj.types.as_ref()?.kind.as_str();
    KINDS
        .iter()
        .find(|(_, k, _)| *k == kind)
        .map(|(group, _, plural)| (*group, *plural))
}

fn plural_of(obj: &DynamicObject) -> Option<&'static str> {
    group_plural(obj).map(|(_, plural)| plural)
}

pub(crate) fn key(obj: &DynamicObject) -> String {
    match plural_of(obj) {
        Some(plural) => format!("{plural}/{}", row_key(obj)),
        None => row_key(obj),
    }
}

fn listed_elsewhere(obj: &DynamicObject) -> bool {
    obj.metadata
        .owner_references
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|r| r.controller == Some(true) && LISTED_OWNERS.contains(&r.kind.as_str()))
}

impl App {
    pub fn workloads_active(&self) -> bool {
        self.workloads.is_some()
    }

    pub(super) fn view_plural(&self) -> &str {
        if self.workloads.is_some() {
            VIEW
        } else {
            &self.kind_plural
        }
    }

    pub(crate) fn watched_plural<'a>(&'a self, key: &'a str) -> &'a str {
        if self.workloads.is_some() {
            key.split_once('/').map_or(key, |(plural, _)| plural)
        } else {
            &self.kind_plural
        }
    }

    pub(crate) fn key_of(&self, obj: &DynamicObject) -> String {
        if self.workloads.is_some() {
            key(obj)
        } else if self.api_resources_active() {
            api_resources::key(obj)
        } else {
            row_key(obj)
        }
    }

    pub(super) fn open_workloads(&mut self, ns: Option<&str>) {
        self.open_workloads_with_filter(ns, String::new());
    }

    pub(super) fn open_workloads_with_filter(&mut self, ns: Option<&str>, filter: String) {
        self.save_history_filter();
        if let Some(ns) = ns {
            self.namespace = normalize_ns(ns);
            self.note_recent_namespace(ns);
            self.remember_namespace();
        }
        self.set_workloads_root(WorkloadsView::default());
        self.filter = filter;
        self.flash = if ns.is_some() {
            format!("Viewing workloads in {}", self.namespace_label())
        } else {
            "Viewing workloads".into()
        };
        self.flash_err = false;
        self.record_history();
        self.start_watch();
    }

    pub(super) fn set_workloads_root(&mut self, view: WorkloadsView) {
        self.set_root_view(identity());
        self.workloads = Some(view);
    }

    pub(super) fn restore_workloads_identity(&mut self) {
        if self.workloads.is_some() {
            self.kind = Some(identity());
            self.kind_plural = VIEW.into();
        }
    }

    pub(super) fn acts_on_row(&self, key: &KeyInput) -> bool {
        if self.workloads.is_none() {
            return false;
        }
        match self.mode {
            Mode::Table => !key.action.is_some_and(|action| {
                Action::FAVORITE_NAMESPACES.contains(&action)
                    || matches!(
                        action,
                        Action::Up
                            | Action::Down
                            | Action::First
                            | Action::Last
                            | Action::PageUp
                            | Action::PageDown
                            | Action::HalfPageUp
                            | Action::HalfPageDown
                            | Action::Left
                            | Action::Right
                            | Action::RangeUp
                            | Action::RangeDown
                            | Action::Mark
                            | Action::MarkRange
                            | Action::Filter
                            | Action::Faults
                            | Action::ToggleOwned
                            | Action::Back
                            | Action::Sort
                            | Action::SortAge
                            | Action::InvertSort
                            | Action::Wide
                            | Action::PreviewToggle
                            | Action::PreviewCycle
                            | Action::PreviewScrollUp
                            | Action::PreviewScrollDown
                            | Action::Namespaces
                            | Action::Contexts
                            | Action::AllNamespaces
                            | Action::HistoryBack
                            | Action::HistoryForward
                            | Action::NextView
                            | Action::PreviousView
                            | Action::Refresh
                            | Action::CopyCell
                            | Action::Exit
                            | Action::Command
                            | Action::Help
                    )
            }),
            Mode::Command
            | Mode::Filter
            | Mode::Help
            | Mode::Namespaces
            | Mode::Contexts
            | Mode::SortPicker
            | Mode::CopyPicker => false,
            _ => true,
        }
    }

    pub(super) fn focus_workload_row(&mut self) {
        if self.workloads.is_none() {
            return;
        }
        if matches!(self.mode, Mode::Table | Mode::Command) {
            self.workload_skipped = 0;
            self.workload_focus = self.selected_ref().and_then(|obj| {
                let plural = plural_of(obj)?;
                let (group, kind, _) = KINDS.iter().find(|(_, _, p)| *p == plural)?;
                self.cluster.resolve_in_group(kind, group)
            });
            if let Some(kind) = &self.workload_focus {
                let prefix = format!("{}/", kind.ar.plural);
                self.workload_skipped = self
                    .marked
                    .iter()
                    .filter(|key| !key.starts_with(&prefix))
                    .count();
            }
        }
        if let Some(kind) = self.workload_focus.clone() {
            self.kind_plural = kind.ar.plural.to_lowercase();
            self.kind = Some(kind);
        }
    }

    pub(super) fn note_skipped_marks(&mut self, before: Mode) {
        let skipped = std::mem::take(&mut self.workload_skipped);
        if before != Mode::Table {
            return;
        }
        let note = if skipped == 0 {
            String::new()
        } else {
            format!(
                " · skips {skipped} marked row{} of other kinds",
                if skipped == 1 { "" } else { "s" }
            )
        };
        match self.mode {
            Mode::Confirm => {
                self.confirm_label.push_str(&note);
                self.confirm_note = note;
            }
            Mode::Prompt => self.prompt_label.push_str(&note),
            _ => {}
        }
    }

    pub(super) fn in_row_focus(&self, obj: &DynamicObject) -> bool {
        self.workloads.is_none()
            || group_plural(obj).is_some_and(|(_, plural)| plural == self.kind_plural)
    }

    pub(super) fn workload_row_visible(&self, obj: &DynamicObject) -> bool {
        self.workloads
            .is_none_or(|view| view.show_owned || !listed_elsewhere(obj))
    }

    pub(super) fn toggle_workloads_owned(&mut self) {
        let Some(view) = self.workloads.as_mut() else {
            return;
        };
        view.show_owned = !view.show_owned;
        let show_owned = view.show_owned;
        self.invalidate_rows();
        self.table_state.select(Some(0));
        self.set_flash(if show_owned {
            "showing owned pods and jobs"
        } else {
            "showing top-level workloads"
        });
    }

    pub(super) fn start_workload_watches(
        &mut self,
        labels: Option<String>,
        fields: Option<String>,
    ) {
        let pattern = self.namespace_is_pattern();
        let namespaces = if pattern {
            self.watch_namespaces()
        } else {
            vec![self.namespace.clone()]
        };
        let mut partitions = Vec::new();
        for (group, kind_name, plural) in KINDS {
            let Some(kind) = self.cluster.resolve_in_group(kind_name, group) else {
                continue;
            };
            let types = TypeMeta {
                api_version: kind.ar.api_version.clone(),
                kind: kind.ar.kind.clone(),
            };
            for namespace in &namespaces {
                let partition = if pattern {
                    format!("{plural}/{namespace}")
                } else {
                    (*plural).to_string()
                };
                partitions.push(partition.clone());
                let (tx, mut rx) = tokio::sync::mpsc::channel(256);
                self.tasks.push(self.cluster.spawn_watch(
                    &kind,
                    namespace,
                    labels.clone(),
                    fields.clone(),
                    self.generation,
                    tx,
                ));
                let out = self.tx.clone();
                let generation = self.generation;
                let types = types.clone();
                self.tasks.push(tokio::spawn(async move {
                    while let Some(event) = rx.recv().await {
                        let event = match event {
                            Msg::Applied {
                                generation,
                                key,
                                mut obj,
                            } => {
                                obj.types = Some(types.clone());
                                Msg::Applied {
                                    generation,
                                    key: format!("{plural}/{key}"),
                                    obj,
                                }
                            }
                            Msg::Deleted { generation, key } => Msg::Deleted {
                                generation,
                                key: format!("{plural}/{key}"),
                            },
                            event => event,
                        };
                        let msg = Msg::NamespaceWatch {
                            generation,
                            namespace: partition.clone(),
                            event: Box::new(event),
                        };
                        if out.send(msg).await.is_err() {
                            break;
                        }
                    }
                }));
            }
        }
        self.store.set_partitions(&partitions, |_, obj| {
            let plural = plural_of(obj)?;
            Some(if pattern {
                format!("{plural}/{}", obj.metadata.namespace.as_deref()?)
            } else {
                plural.to_string()
            })
        });
    }
}
