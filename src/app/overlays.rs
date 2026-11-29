use super::actions::forward_target;
use super::*;

impl App {
    pub(super) fn key_containers(&mut self, key: KeyInput) {
        let len = self.container_list.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => self.mode = Mode::Table,
            (Some(Action::Down), _) => list_step(&mut self.container_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.container_state, len, false),
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                &mut self.container_state,
                len,
                a.page_size(self.picker_page_items),
                true,
            ),
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                &mut self.container_state,
                len,
                a.page_size(self.picker_page_items),
                false,
            ),
            (Some(Action::Logs), _) => {
                if let Some(i) = self.container_state.selected()
                    && let Some(c) = self.container_list.get(i).cloned()
                    && let Some((ns, name)) = self.container_pod.clone()
                {
                    self.launch_logs(
                        LogSource::Single {
                            ns,
                            pod: name.clone(),
                            container: Some(c.clone()),
                            previous: false,
                        },
                        format!("{name}:{c} — logs"),
                    );
                }
            }
            (Some(Action::PreviousLogs), _) => {
                if let Some(i) = self.container_state.selected()
                    && let Some(c) = self.container_list.get(i).cloned()
                    && let Some((ns, name)) = self.container_pod.clone()
                {
                    self.launch_logs(
                        LogSource::Single {
                            ns,
                            pod: name.clone(),
                            container: Some(c.clone()),
                            previous: true,
                        },
                        format!("{name}:{c} — previous logs"),
                    );
                }
            }
            (Some(Action::Shell), _) => {
                if let Some(i) = self.container_state.selected()
                    && let Some(c) = self.container_list.get(i).cloned()
                    && let Some((ns, name)) = self.container_pod.clone()
                {
                    self.request_exec_target(ns, name, Some(c));
                }
            }
            (Some(Action::ProviderLogs), _) => {
                if let Some(i) = self.container_state.selected()
                    && let Some(c) = self.container_list.get(i).cloned()
                    && let Some((ns, name)) = self.container_pod.clone()
                {
                    self.launch_provider_container_logs(ns, name, c);
                }
            }
            // Transfer files to/from this container (`kubectl cp -c`).
            (Some(Action::Transfer), _) => {
                if let Some(i) = self.container_state.selected()
                    && let Some(c) = self.container_list.get(i).cloned()
                    && let Some((ns, name)) = self.container_pod.clone()
                {
                    self.open_transfer_menu(ns, name, Some(c));
                }
            }
            // Debug an ephemeral container targeting this container's namespace
            // (`kubectl debug --target`), using the pod captured when the
            // picker opened so watch updates cannot redirect it.
            (Some(Action::Debug), _) => {
                if let Some(i) = self.container_state.selected()
                    && let Some(c) = self.container_list.get(i).cloned()
                    && let Some((ns, name)) = self.container_pod.clone()
                {
                    self.mode = Mode::Table;
                    self.request_debug_target(ns, name, Some(c), None);
                }
            }
            _ => {}
        }
    }

    /// Execute a confirmed action. Shared by the y/n confirm dialog and the
    /// guardrail typed-confirmation prompt.
    pub(super) fn run_confirm_action(&mut self, action: ConfirmAction, epoch: u64) {
        if epoch != self.context_epoch {
            if matches!(action, ConfirmAction::PvcShell { .. }) {
                self.pvc_shell_cancelled();
            }
            self.flash_warn("context changed — action cancelled");
            return;
        }
        if action.is_mutating() && self.deny_readonly() {
            if matches!(action, ConfirmAction::PvcShell { .. }) {
                self.pvc_shell_cancelled();
            }
            return;
        }
        match action {
            ConfirmAction::Delete {
                kind,
                targets,
                force,
                cascade,
                ..
            } => {
                self.do_delete(kind, targets, force, cascade);
                self.clear_marks();
            }
            ConfirmAction::Edit { argv, label } => {
                self.note_action("edit", label);
                self.pending = Some(Suspend::Shell(argv));
                self.reload_after_suspend = self.confirm_over_document();
            }
            ConfirmAction::SecretEdit {
                kind,
                name,
                ns,
                patch,
            } => self.apply_secret_edit(kind, name, ns, patch),
            ConfirmAction::Exec {
                ns,
                name,
                container,
            } => {
                self.exec_into(ns, name, container);
            }
            ConfirmAction::Attach {
                ns,
                name,
                container,
            } => {
                self.attach_into(ns, name, container);
            }
            ConfirmAction::Transfer {
                ns,
                pod,
                container,
                upload,
                src,
                dest,
            } => {
                self.start_transfer(ns, pod, container, upload, src, dest);
            }
            ConfirmAction::Drain { targets, options } => {
                self.do_drain_nodes(targets, options);
                self.clear_marks();
            }
            ConfirmAction::CsrDecision {
                kind,
                approve,
                objs,
            } => {
                self.do_csr_decision(kind, approve, objs);
                self.clear_marks();
            }
            ConfirmAction::Restart { kind, targets } => {
                self.do_restart(kind, targets);
                self.clear_marks();
            }
            ConfirmAction::HelmRollback { ns, name, revision } => {
                self.do_helm_rollback(ns, name, revision);
            }
            ConfirmAction::RolloutUndo {
                kind,
                workload,
                name,
                uid,
                revision,
                rev,
            } => {
                self.do_rollout_undo(kind, workload, name, uid, revision, *rev);
            }
            ConfirmAction::ArgocdSyncPrune {
                kind,
                targets,
                from_argocd,
                resources,
            } => {
                self.do_argocd_sync(kind, targets, true, from_argocd, resources);
            }
            ConfirmAction::HelmUninstall { targets } => {
                self.do_helm_uninstall(targets);
                self.clear_marks();
            }
            ConfirmAction::Manifest { verb, plan } => self.do_manifest(verb, plan),
            ConfirmAction::NodeDebug {
                node,
                image,
                namespace,
                profile,
            } => {
                self.do_node_debug(node, image, namespace, profile);
            }
            ConfirmAction::Debug {
                ns,
                pod,
                target,
                image,
                recovery,
            } => self.do_debug(ns, pod, target, image, recovery),
            ConfirmAction::CleanupDebuggers => {
                self.do_cleanup_debuggers();
            }
            ConfirmAction::Plugin {
                jobs,
                name,
                mode,
                timeout,
                ..
            } => {
                self.launch_plugin(jobs, name, mode, timeout);
            }
            ConfirmAction::PvcHelper { ns, claim, intent } => {
                self.create_pvc_helper(ns, claim, intent);
            }
            ConfirmAction::PvcShell {
                ns,
                pod,
                container,
                path,
                claim,
            } => self.do_pvc_shell(ns, pod, container, path, claim),
            ConfirmAction::PvcClean { scope } => self.cleanup_pvc_helpers(scope),
            ConfirmAction::Authenticate { context, switch } => {
                self.pending = Some(Suspend::Authenticate { context, switch });
            }
        }
    }

    pub(super) fn key_confirm(&mut self, key: KeyInput) {
        match (key.action, key.code) {
            (Some(Action::Accept), _) => {
                let back = self.overlay_return();
                let epoch = self.confirm_epoch;
                if let Some(action) = self.confirm_action.take() {
                    self.run_confirm_action(action, epoch);
                }
                // An action that opened a view of its own (a shell suspend, a
                // fresh browser) has already set the mode; only fall back to
                // where the dialog came from if it didn't.
                if self.mode == Mode::Confirm {
                    self.mode = back;
                }
                self.confirm_return = Mode::Table;
            }
            (Some(Action::Force), _) => {
                if self.confirm_epoch != self.context_epoch {
                    self.confirm_action = None;
                    self.mode = self.overlay_return();
                    self.confirm_return = Mode::Table;
                    self.flash_warn("context changed — action cancelled");
                    return;
                }
                let candidate = match self.confirm_action.as_ref() {
                    Some(ConfirmAction::Delete {
                        kind,
                        targets,
                        force,
                        cascade,
                        managed,
                    }) => Some((
                        kind.ar.plural.to_lowercase(),
                        targets.clone(),
                        !*force,
                        *cascade,
                        managed.clone(),
                    )),
                    _ => None,
                };
                let Some((plural, targets, next_force, cascade, managed)) = candidate else {
                    return;
                };
                let action = if next_force { "force-delete" } else { "delete" };
                let Some(level) = self.guard(action, &plural, &targets, ConfirmLevel::Plain) else {
                    return;
                };
                let mut label = delete_confirm_label(
                    &plural,
                    &targets,
                    next_force,
                    cascade,
                    managed.as_deref(),
                );
                label.push_str(&self.confirm_note);
                if level != ConfirmLevel::Plain {
                    let Some(ConfirmAction::Delete {
                        kind,
                        targets,
                        cascade,
                        managed,
                        ..
                    }) = self.confirm_action.take()
                    else {
                        return;
                    };
                    let name_hint = if targets.len() == 1 {
                        targets[0].0.clone()
                    } else {
                        targets.len().to_string()
                    };
                    let note = std::mem::take(&mut self.confirm_note);
                    self.begin_guarded(
                        ConfirmAction::Delete {
                            kind,
                            targets,
                            force: next_force,
                            cascade,
                            managed,
                        },
                        label,
                        level,
                        name_hint,
                    );
                    if self.mode == Mode::Prompt && !note.is_empty() {
                        self.prompt_label.push_str(&note);
                    }
                } else {
                    if let Some(ConfirmAction::Delete { force, .. }) = self.confirm_action.as_mut()
                    {
                        *force = next_force;
                    }
                    self.confirm_label = label;
                }
            }
            (Some(Action::Cascade), _) => {
                let update = match self.confirm_action.as_mut() {
                    Some(ConfirmAction::Delete {
                        kind,
                        targets,
                        force,
                        cascade,
                        managed,
                    }) => {
                        *cascade = cascade.next();
                        Some((
                            kind.ar.plural.clone(),
                            targets.clone(),
                            *force,
                            *cascade,
                            managed.clone(),
                        ))
                    }
                    _ => None,
                };
                if let Some((plural, targets, force, cascade, managed)) = update {
                    self.confirm_label =
                        delete_confirm_label(&plural, &targets, force, cascade, managed.as_deref());
                    self.confirm_label.push_str(&self.confirm_note);
                }
            }
            (Some(Action::Back), _) => {
                // A cancelled PVC shell leaves state (possibly a helper pod)
                // that only the suspend-and-return path would have cleaned up.
                let back = self.overlay_return();
                let cancelled = self.confirm_action.take();
                if matches!(cancelled, Some(ConfirmAction::PvcShell { .. })) {
                    self.pvc_shell_cancelled();
                }
                self.mode = back;
                self.confirm_return = Mode::Table;
                if matches!(cancelled, Some(ConfirmAction::Authenticate { .. })) {
                    self.abandon_switch_destination();
                    // Never connected: the picker is the only useful place to be.
                    if !self.cluster.connected {
                        self.open_contexts();
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn key_prompt(&mut self, key: KeyInput) {
        if edit_action(key.action, &mut self.prompt_input) {
            return;
        }
        match (key.action, key.code) {
            (Some(Action::Back), _) => {
                // Most prompts start at (and return to) the table; the
                // lookback and rename-context prompts return to the view
                // they were opened from.
                self.mode = if matches!(
                    self.prompt_kind,
                    Some(
                        PromptKind::PortForwardRemote { .. } | PromptKind::PortForwardLocal { .. }
                    )
                ) {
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
                };
                let cancelled = self.prompt_kind.take();
                if matches!(
                    cancelled,
                    Some(PromptKind::GuardConfirm { ref action, .. })
                        if matches!(**action, ConfirmAction::PvcShell { .. })
                ) {
                    self.pvc_shell_cancelled();
                }
                self.confirm_return = Mode::Table;
            }
            (Some(Action::Accept), _) => {
                let input = self.prompt_input.trim().to_string();
                if matches!(self.prompt_kind, Some(PromptKind::PortForwardLocal { .. }))
                    && !input.parse::<u16>().is_ok_and(|port| port > 0)
                {
                    self.flash_warn("local port must be a number from 1 to 65535");
                    return;
                }
                if matches!(self.prompt_kind, Some(PromptKind::PortForwardRemote { .. }))
                    && !valid_remote_port(&input)
                {
                    self.flash_warn("remote port must be a number from 1 to 65535 or a port name");
                    return;
                }
                if matches!(self.prompt_kind, Some(PromptKind::PortForwardLocal { .. }))
                    && !self.local_forward_port_available(&input)
                {
                    return;
                }
                self.mode = if self.prompt_over_logs() {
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
                };
                let epoch = self.prompt_epoch;
                let prompt = self.prompt_kind.take();
                if let Some(ref kind) = prompt
                    && kind.is_context_scoped()
                    && epoch != self.context_epoch
                {
                    if matches!(
                        kind,
                        PromptKind::GuardConfirm { action, .. }
                            if matches!(**action, ConfirmAction::PvcShell { .. })
                    ) {
                        self.pvc_shell_cancelled();
                    }
                    self.flash_warn("context changed — action cancelled");
                } else if let Some(ref kind) = prompt
                    && kind.is_mutating()
                    && self.deny_readonly()
                {
                    // `deny_readonly` flashed why.
                } else {
                    match prompt {
                        Some(PromptKind::Scale { targets }) => match input.parse::<i32>() {
                            Ok(n) if n >= 0 => self.do_scale(targets, n),
                            _ => self.flash_warn("invalid replica count"),
                        },
                        // Custom… chains two prompts: the remote port first, then
                        // the local port prefilled with the remote one.
                        Some(PromptKind::PortForwardRemote { ns, name }) => {
                            self.prompt_label = format!("Local port for {name}, remote {input}:");
                            self.prompt_input = if input.parse::<u16>().is_ok() {
                                input.clone()
                            } else {
                                String::new()
                            };
                            self.arm_prompt(PromptKind::PortForwardLocal {
                                ns,
                                target: forward_target(&self.kind_plural, &name),
                                remote: input,
                            });
                            self.mode = Mode::Prompt;
                        }
                        Some(PromptKind::PortForwardLocal { ns, target, remote }) => {
                            if !self.start_port_forward(
                                ns.clone(),
                                target.clone(),
                                format!("{input}:{remote}"),
                            ) {
                                self.arm_prompt(PromptKind::PortForwardLocal {
                                    ns,
                                    target,
                                    remote,
                                });
                                self.mode = Mode::Prompt;
                            }
                        }
                        Some(PromptKind::SetImage {
                            ns,
                            name,
                            plural,
                            container,
                        }) => {
                            if input.is_empty() {
                                self.flash_warn("no image given");
                            } else {
                                self.do_set_image(ns, name, plural, container, input);
                            }
                        }
                        Some(PromptKind::ChartVersion { ns, name }) => {
                            if input.is_empty() {
                                self.flash_warn("no chart version given");
                            } else {
                                self.do_set_chart_version(ns, name, input);
                            }
                        }
                        Some(PromptKind::Debug {
                            ns,
                            pod,
                            target,
                            recovery,
                        }) => {
                            if input.is_empty() {
                                self.flash_warn("no debug image given");
                            } else {
                                self.confirm_debug(ns, pod, target, input, recovery);
                            }
                        }
                        // The transfer prompts chain: source path first, then the
                        // destination (prefilled with the source's file name on
                        // download, since it usually lands in the CWD as-is).
                        Some(PromptKind::Transfer {
                            ns,
                            pod,
                            container,
                            upload,
                            src: None,
                        }) => {
                            if input.is_empty() {
                                self.flash_warn("no path given — transfer cancelled");
                            } else {
                                self.prompt_label = if upload {
                                    format!("Upload {input} to {pod} — remote path:")
                                } else {
                                    format!("Download {pod}:{input} — local path:")
                                };
                                self.prompt_input = if upload {
                                    String::new()
                                } else {
                                    input.rsplit('/').next().unwrap_or_default().to_string()
                                };
                                self.arm_prompt(PromptKind::Transfer {
                                    ns,
                                    pod,
                                    container,
                                    upload,
                                    src: Some(input),
                                });
                                self.mode = Mode::Prompt;
                            }
                        }
                        Some(PromptKind::Transfer {
                            ns,
                            pod,
                            container,
                            upload,
                            src: Some(src),
                        }) => {
                            if input.is_empty() {
                                self.flash_warn("no path given — transfer cancelled");
                            } else {
                                self.do_transfer(ns, pod, container, upload, src, input);
                            }
                        }
                        // Empty input = cancel, keep the current period.
                        Some(PromptKind::LogLookback) if !input.is_empty() => {
                            self.apply_log_lookback(&input)
                        }
                        Some(PromptKind::LogLookback) => {}
                        Some(PromptKind::GuardConfirm { expected, action }) => {
                            if input == expected {
                                self.run_confirm_action(*action, epoch);
                            } else {
                                self.flash_warn("guardrail: input did not match — cancelled");
                                // Same teardown as an Esc: the action is dropped
                                // here too, so anything it was holding — a helper
                                // pod, a pending suspend — has to be released.
                                if matches!(*action, ConfirmAction::PvcShell { .. }) {
                                    self.pvc_shell_cancelled();
                                }
                            }
                        }
                        // Empty input = cancel, keep the old name.
                        Some(PromptKind::RenameContext { old }) if !input.is_empty() => {
                            self.rename_context(old, input);
                        }
                        Some(PromptKind::RenameContext { .. }) => {}
                        None => {}
                    }
                }
                // The prompt is done with, whichever way it went; leaving the
                // marker set would aim the next confirm dialog at a view that
                // has nothing to do with it.
                self.confirm_return = Mode::Table;
            }
            (Some(Action::Backspace), _) => {
                self.prompt_input.pop();
            }
            (None, KeyCode::Char(c)) if key.is_text() => self.prompt_input.push(c),
            _ => {}
        }
    }

    /// Port-forward picker (`f` on a pod/service): single-select over the
    /// object's declared ports, plus a "Custom…" entry that asks for the
    /// remote port and then the local port.
    pub(super) fn key_port_forward_picker(&mut self, key: KeyInput) {
        let len = self.pf_picker_items.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => self.mode = Mode::Table,
            (Some(Action::Down), _) => list_step(&mut self.pf_picker_state, len, true),
            (Some(Action::Up), _) => list_step(&mut self.pf_picker_state, len, false),
            (Some(a @ (Action::PageDown | Action::HalfPageDown)), _) => list_page(
                &mut self.pf_picker_state,
                len,
                a.page_size(self.picker_page_items),
                true,
            ),
            (Some(a @ (Action::PageUp | Action::HalfPageUp)), _) => list_page(
                &mut self.pf_picker_state,
                len,
                a.page_size(self.picker_page_items),
                false,
            ),
            (Some(Action::Accept | Action::Edit), _) => {
                let Some(i) = self.pf_picker_state.selected() else {
                    return;
                };
                let Some(item) = self.pf_picker_items.get(i).cloned() else {
                    return;
                };
                let Some((ns, name)) = self.pf_picker_target.clone() else {
                    return;
                };
                if item == "Custom…" {
                    if key.action == Some(Action::Edit) {
                        return;
                    }
                    self.prompt_label = format!("Remote port for {name}:");
                    self.prompt_input.clear();
                    self.arm_prompt(PromptKind::PortForwardRemote { ns, name });
                    self.mode = Mode::Prompt;
                } else {
                    let ports = item.split_whitespace().next().unwrap_or(&item).to_string();
                    if key.action == Some(Action::Edit) {
                        let Some((local, remote)) = ports.split_once(':') else {
                            return;
                        };
                        self.prompt_label = format!("Local port for {name}, remote {remote}:");
                        self.prompt_input = local.to_string();
                        self.arm_prompt(PromptKind::PortForwardLocal {
                            ns,
                            target: forward_target(&self.kind_plural, &name),
                            remote: remote.to_string(),
                        });
                        self.mode = Mode::Prompt;
                        return;
                    }
                    if !self.local_forward_port_available(&ports) {
                        return;
                    }
                    let target = forward_target(&self.kind_plural, &name);
                    self.start_port_forward(ns, target, ports);
                    self.mode = Mode::Table;
                }
            }
            _ => {}
        }
    }
}

/// A remote port for `kubectl port-forward`: a number from 1 to 65535, or a
/// named port (IANA_SVC_NAME) that kubectl resolves against the target.
fn valid_remote_port(input: &str) -> bool {
    if let Ok(port) = input.parse::<u16>() {
        return port > 0;
    }
    (1..=15).contains(&input.len())
        && input
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && input.bytes().any(|b| b.is_ascii_lowercase())
        && !input.starts_with('-')
        && !input.ends_with('-')
        && !input.contains("--")
}
