use super::*;

const NOTE_MAX: usize = 80;

pub(super) const NOTIFY_MAX_CONCURRENT: usize = 4;

const NOTIFY_CMD_TIMEOUT: Duration = Duration::from_secs(15);

impl App {
    pub(super) fn toggle_notify(&mut self, note: &str) {
        let note = crate::text::ellipsize(note.trim(), NOTE_MAX);
        let note = note.as_str();
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            self.flash_warn("notify is not available for Helm views");
            return;
        }
        let Some(kind) = self.kind.clone() else {
            self.flash_warn("select a resource first");
            return;
        };
        let Some((key, name, ns)) = self.selected_ref().map(|obj| {
            (
                row_key(obj),
                obj.metadata.name.clone().unwrap_or_default(),
                obj.metadata.namespace.clone().unwrap_or_default(),
            )
        }) else {
            self.flash_warn("no selection to notify on");
            return;
        };
        let id = format!("{}/{key}", self.kind_plural);
        if !note.is_empty() && self.notify_tasks.contains_key(&id) {
            self.notify_notes.insert(id, note.to_string());
            self.flash = format!("notify note: {key} - {note}");
            self.flash_err = false;
            return;
        }
        if let Some(handle) = self.notify_tasks.remove(&id) {
            handle.abort();
            self.notify_notes.remove(&id);
            self.flash = format!(
                "notify off: {key} ({} still active)",
                self.notify_tasks.len()
            );
            self.flash_err = false;
            return;
        }
        if name.is_empty() {
            self.flash_warn("object has no name to watch");
            return;
        }
        let label = format!("{}/{name}", trim_s(&self.kind_plural));
        let plural = self.kind_plural.clone();
        let client = self.cluster.client.clone();
        let ar = kind.ar.clone();
        let namespaced = kind.namespaced;
        let tx = self.tx.clone();
        let epoch = self.notify_epoch;
        let task_id = id.clone();

        let handle = tokio::spawn(async move {
            let api = crate::k8s::dynamic_api(client, &ar, namespaced, &ns);
            let cfg = watcher::Config::default()
                .any_semantic()
                .fields(&format!("metadata.name={name}"));
            let mut stream = watcher(api, cfg).boxed();
            let mut prev: Option<DynamicObject> = None;
            let mut synced = false;
            while let Some(event) = stream.next().await {
                match event {
                    Ok(watcher::Event::Apply(o)) | Ok(watcher::Event::InitApply(o)) => {
                        // One watch event → ONE notification. A single change
                        // often carries several transitions (phase + Ready +
                        // restarts); separate notifications land microseconds
                        // apart, and notification sinks rate-limit such bursts
                        // (herdr drops all but the first), so joining is what
                        // keeps them deliverable — and more readable.
                        let items: Vec<String> = match &prev {
                            Some(p) => crate::timeline::transitions(p, &o, &plural)
                                .into_iter()
                                .map(|(_, text)| text)
                                .collect(),
                            None if synced => vec!["created".into()],
                            None => Vec::new(),
                        };
                        if !items.is_empty() {
                            let text = format!("{label}: {}", items.join(" · "));
                            let msg = Msg::Notify {
                                epoch,
                                id: task_id.clone(),
                                text,
                            };
                            if tx.send(msg).await.is_err() {
                                return;
                            }
                        }
                        prev = Some(o);
                    }
                    Ok(watcher::Event::Delete(_)) => {
                        prev = None;
                        if tx
                            .send(Msg::Notify {
                                epoch,
                                id: task_id.clone(),
                                text: format!("{label}: deleted"),
                            })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(watcher::Event::Init) => {}
                    Ok(watcher::Event::InitDone) => synced = true,
                    // The watcher self-heals; a transient error is not a
                    // state change worth ringing a bell for.
                    Err(_) => {}
                }
            }
        });
        self.notify_tasks.insert(id.clone(), handle);
        self.flash = if note.is_empty() {
            format!(
                "notify on: {key} — changes flash + bell ({} active)",
                self.notify_tasks.len()
            )
        } else {
            self.notify_notes.insert(id, note.to_string());
            format!(
                "notify on: {key} - {note} ({} active)",
                self.notify_tasks.len()
            )
        };
        self.flash_err = false;
    }

    pub(super) fn stop_notifications(&mut self) {
        self.notify_epoch += 1;
        for (_, task) in self.notify_tasks.drain() {
            task.abort();
        }
        self.notify_notes.clear();
        self.pending_notify.clear();
    }

    // The message the main loop should deliver (bell, escape sequence,
    // notifier subprocess), if any arrived since the last frame. Multiple
    // pending notifications join into one message — one delivery per frame,
    // bounded, so bursts survive sink rate limiting.
    pub fn take_notification(&mut self) -> Option<String> {
        if self.pending_notify.is_empty() {
            return None;
        }
        let text = self.pending_notify.join(" · ");
        self.pending_notify.clear();
        Some(crate::text::ellipsize(&text, 300))
    }

    // Deliver one `:notify` event through the notifier subprocess, when one
    // applies (`[notify] command`, or the herdr auto-detection) — the route
    // that survives terminal multiplexers, which swallow pane escape
    // sequences. Fire-and-forget with nulled stdio; a notifier that can't
    // even start is worth one warning, not a broken TUI.
    pub fn run_notify_command(&mut self, text: &str) {
        let Some(argv) = notification_command(&self.notify_cfg, in_herdr_pane(), text) else {
            return;
        };
        let Ok(permit) = self.notify_permits.clone().try_acquire_owned() else {
            crate::log_warn!(
                "notify.command",
                command = argv[0],
                reason = "concurrency limit reached"
            );
            return;
        };
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        match cmd.spawn() {
            Ok(mut child) => {
                tokio::spawn(async move {
                    let _permit = permit;
                    if tokio::time::timeout(NOTIFY_CMD_TIMEOUT, child.wait())
                        .await
                        .is_err()
                    {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                    }
                });
            }
            Err(e) => {
                drop(permit);
                self.flash_warn(&format!("notify command '{}' failed: {e}", argv[0]));
            }
        }
    }
}

// Whether this process runs inside a herdr pane (herdr exports its socket
// path into every pane's environment). Always false under test, so a suite
// run inside a herdr pane doesn't pop real toasts.
fn in_herdr_pane() -> bool {
    !cfg!(test) && std::env::var_os("HERDR_SOCKET_PATH").is_some()
}

// The notifier argv for one notification, if any applies. An explicit
// `[notify] command` wins: `$MESSAGE` substitutes as whole arguments (never
// spliced into a shell string), and with no placeholder the message is
// appended. With no command configured, a herdr pane auto-routes through
// `herdr notification show`, which delivers via herdr's own `ui.toast`
// setting — pane escape sequences would be swallowed there anyway.
pub fn notification_command(
    cfg: &crate::config::NotifyConfig,
    in_herdr: bool,
    text: &str,
) -> Option<Vec<String>> {
    let explicit = cfg
        .command
        .first()
        .is_some_and(|exe| !exe.trim().is_empty());
    if explicit {
        let mut argv: Vec<String> = cfg.command.clone();
        let mut substituted = false;
        for arg in argv.iter_mut().skip(1) {
            if arg.contains("$MESSAGE") {
                *arg = arg.replace("$MESSAGE", text);
                substituted = true;
            }
        }
        if !substituted {
            argv.push(text.to_string());
        }
        return Some(argv);
    }
    if in_herdr {
        return Some(vec![
            "herdr".into(),
            "notification".into(),
            "show".into(),
            "sofka".into(),
            "--body".into(),
            text.to_string(),
        ]);
    }
    None
}

pub fn notification_sequence(text: &str, cfg: &crate::config::NotifyConfig) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    let mut seq = String::new();
    if cfg.bell {
        seq.push('\x07');
    }
    let desktop = match cfg.desktop.as_str() {
        d @ ("osc9" | "osc777" | "both" | "off") => d,
        _ => "osc777",
    };
    if matches!(desktop, "osc9" | "both") {
        seq.push_str(&format!("\x1b]9;sofka: {clean}\x07"));
    }
    if matches!(desktop, "osc777" | "both") {
        seq.push_str(&format!("\x1b]777;notify;sofka;{clean}\x07"));
    }
    seq
}
