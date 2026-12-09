use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use clap::CommandFactory;
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};
use clap_complete::env::{CompleteEnv, Shells};
use sofka::{k8s, plugin_catalog, plugin_install};

#[cfg(windows)]
mod windows;

const ENV: &str = "SOFKA_COMPLETE";
const WORKER: &str = "SOFKA_COMPLETE_WORKER";
const TIMEOUT: Duration = Duration::from_secs(2);

pub fn write_registration(shell: clap_complete::Shell, out: &mut dyn Write) -> std::io::Result<()> {
    Shells::builtins()
        .completer(&shell.to_string())
        .ok_or_else(|| std::io::Error::other("unsupported completion shell"))?
        .write_registration(ENV, "sofka", "sofka", "sofka", out)
}

pub fn try_complete() -> bool {
    let Some(shell) = std::env::var_os(ENV).filter(|s| !s.is_empty() && s != "0") else {
        return false;
    };
    let mut args: Vec<OsString> = std::env::args_os().collect();
    if std::env::var_os(WORKER).is_some() {
        #[cfg(unix)]
        k8s::keep_exec_plugins_in_process_group();
        #[cfg(windows)]
        if !windows::wait_for_parent() {
            return true;
        }
        let offset = args
            .iter()
            .position(|a| a == "--")
            .map(|i| i + 1)
            .unwrap_or(args.len());
        let mut index = match shell.to_str() {
            Some("fish" | "powershell") => args.len().saturating_sub(offset + 1),
            _ => std::env::var("_CLAP_COMPLETE_INDEX")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or_default(),
        };
        if shell == "bash" {
            let mut words = args.split_off(offset);
            normalize_bash_words(&mut words, &mut index);
            args.extend(words);
            // SAFETY: the completion worker has not started any threads.
            unsafe {
                std::env::set_var("_CLAP_COMPLETE_INDEX", index.to_string());
            }
        }
        let words = &args[offset..];
        let selection = Selection::from_words(&words[..index.min(words.len())]);
        let _ = CompleteEnv::with_factory(|| command(selection.clone()))
            .var(ENV)
            .try_complete(args.clone(), std::env::current_dir().ok().as_deref());
        return true;
    }
    let result = (|| {
        let exe = std::env::current_exe().ok()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let output = runtime.block_on(async {
            let mut command = tokio::process::Command::new(exe);
            command
                .args(&args[1..])
                .env(WORKER, "1")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .stdout(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(unix)]
            configure_unix_worker(&mut command);
            #[cfg(windows)]
            command.stdin(Stdio::piped());
            let child = command.spawn().ok()?;
            #[cfg(unix)]
            {
                run_unix_worker(child, TIMEOUT).await
            }
            #[cfg(windows)]
            {
                tokio::time::timeout(TIMEOUT, async {
                    let (_job, child) = windows::start_worker(child).await?;
                    child.wait_with_output().await
                })
                .await
                .ok()?
                .ok()
            }
            #[cfg(not(any(unix, windows)))]
            {
                tokio::time::timeout(TIMEOUT, child.wait_with_output())
                    .await
                    .ok()?
                    .ok()
            }
        });
        runtime.shutdown_timeout(Duration::from_millis(200));
        output
    })();
    if let Some(output) = result.filter(|o| o.status.success()) {
        let _ = std::io::stdout().lock().write_all(&output.stdout);
    }
    true
}

#[cfg(unix)]
fn configure_unix_worker(command: &mut tokio::process::Command) {
    // SAFETY: `setsid` is async-signal-safe. Creating a new session detaches
    // the completion worker from any controlling terminal while making its PID
    // the leader of a new process group (`pgid == pid`), so exec credential
    // helpers stay in the same process group and die with `kill(-pgid)`.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(unix)]
fn wait_unreaped(pid: u32) -> std::io::Result<()> {
    // SAFETY: `siginfo_t` is zero-initialized and populated by the kernel.
    // `WEXITED | WNOWAIT` waits for the child to become a zombie without
    // reaping it, keeping `pid` reserved until after `kill(-pgid, SIGKILL)`.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        loop {
            let rc = libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            );
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

#[cfg(unix)]
async fn run_unix_worker(
    mut child: tokio::process::Child,
    timeout: Duration,
) -> Option<std::process::Output> {
    use tokio::io::AsyncReadExt as _;

    let pid = child.id()?;
    let mut stdout = child.stdout.take()?;
    let mut read_stdout = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf).await;
        buf
    });
    let mut exited = tokio::task::spawn_blocking(move || wait_unreaped(pid));
    let timed_out = tokio::time::timeout(timeout, &mut exited).await.is_err();
    // Kill the entire worker process group BEFORE reaping `child` so PID reuse
    // cannot hit an unrelated process group and any surviving credential
    // helpers are terminated on both timeout and normal exit.
    // SAFETY: `child` leads its own process group (`pgid == pid`) and has not
    // been reaped yet.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
    if timed_out {
        let _ = exited.await;
    }
    let Ok(status) = child.wait().await else {
        read_stdout.abort();
        return None;
    };
    if timed_out {
        read_stdout.abort();
        return None;
    }
    let stdout = match tokio::time::timeout(Duration::from_millis(100), &mut read_stdout).await {
        Ok(Ok(buf)) => buf,
        _ => {
            read_stdout.abort();
            return None;
        }
    };
    Some(std::process::Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

fn normalize_bash_words(words: &mut Vec<OsString>, index: &mut usize) {
    // Bash can split --option=value at '=' in COMP_WORDS.
    let command = super::Args::command();
    let mut i = 1;
    while i < words.len() && i <= *index {
        let previous = words[i - 1].to_string_lossy();
        let takes_value = previous.strip_prefix("--").is_some_and(|name| {
            command
                .get_arguments()
                .any(|a| a.get_long() == Some(name) && a.get_action().takes_values())
        });
        if words[i] == "=" && takes_value {
            if i == *index {
                words[i] = OsString::new();
            } else {
                words.remove(i);
                *index -= 1;
            }
        }
        i += 1;
    }
}

#[derive(Clone, Default, Debug, PartialEq)]
struct Selection {
    kubeconfig: Option<PathBuf>,
    context: Option<String>,
    catalog: Option<String>,
    allow_v1_client_cert: bool,
    no_tls_resumption: bool,
}

impl Selection {
    fn from_words(words: &[OsString]) -> Self {
        let mut selection = Self::default();
        let mut command = super::Args::command();
        command.build();
        let mut words = words.iter().skip(1);
        while let Some(word) = words.next() {
            if word == "--" {
                break;
            }
            let text = word.to_string_lossy();
            if let Some(long) = text.strip_prefix("--") {
                let (name, inline) = long
                    .split_once('=')
                    .map_or((long, None), |(n, v)| (n, Some(v)));
                let Some(arg) = command.get_arguments().find(|a| a.get_long() == Some(name)) else {
                    continue;
                };
                let value = if arg.get_action().takes_values() {
                    inline.map(OsString::from).or_else(|| words.next().cloned())
                } else {
                    None
                };
                match name {
                    "kubeconfig" => selection.kubeconfig = value.map(PathBuf::from),
                    "context" => selection.context = value.and_then(|v| v.into_string().ok()),
                    "allow-v1-client-cert" => selection.allow_v1_client_cert = true,
                    "no-tls-resumption" => selection.no_tls_resumption = true,
                    "catalog" => selection.catalog = value.and_then(|v| v.into_string().ok()),
                    _ => (),
                }
            } else if let Some(shorts) = text.strip_prefix('-') {
                for (i, short) in shorts.char_indices() {
                    if command
                        .get_arguments()
                        .any(|a| a.get_short() == Some(short) && a.get_action().takes_values())
                    {
                        if i + short.len_utf8() == shorts.len() {
                            words.next();
                        }
                        break;
                    }
                }
            } else {
                let subcommand = command
                    .get_subcommands()
                    .find(|c| c.get_name() == text)
                    .cloned();
                if let Some(subcommand) = subcommand {
                    command = subcommand;
                }
            }
        }
        selection
    }

    fn kubeconfig(&self) -> Option<kube::config::Kubeconfig> {
        match &self.kubeconfig {
            Some(path) => kube::config::Kubeconfig::read_from(path),
            None => kube::config::Kubeconfig::read(),
        }
        .ok()
    }

    fn resolved_config(&self) -> sofka::config::Config {
        let config = self.kubeconfig();
        let context = self
            .context
            .as_deref()
            .or_else(|| config.as_ref().and_then(|c| c.current_context.as_deref()))
            .unwrap_or_default();
        let cluster = config
            .as_ref()
            .and_then(|c| c.contexts.iter().find(|c| c.name == context))
            .and_then(|c| c.context.as_ref())
            .map(|c| c.cluster.as_str())
            .unwrap_or_default();
        let (loader, _) = sofka::config::ConfigLoader::load();
        loader.resolve_read_only(context, cluster).config
    }

    fn cluster_values(&self, namespaces: bool) -> Vec<String> {
        let Some(config) = self.kubeconfig() else {
            return vec![];
        };
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return vec![];
        };
        runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_millis(1200),
                k8s::completion::values(
                    config,
                    self.context.as_deref(),
                    namespaces,
                    self.allow_v1_client_cert,
                    self.no_tls_resumption,
                ),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
        })
    }
}

fn candidates(values: Vec<String>, current: &OsStr) -> Vec<CompletionCandidate> {
    let prefix = current.to_string_lossy();
    let mut values: Vec<_> = values
        .into_iter()
        .filter(|value| value.starts_with(prefix.as_ref()) && !value.chars().any(char::is_control))
        .collect();
    values.sort();
    values.dedup();
    values.into_iter().map(CompletionCandidate::new).collect()
}

fn bookmark_values(cfg: &sofka::config::Config) -> Vec<String> {
    cfg.bookmarks
        .iter()
        .map(|b| b.name.clone())
        .filter(|name| !name.trim().is_empty())
        .collect()
}

fn command(selection: Selection) -> clap::Command {
    let catalog = selection.catalog.clone();
    let contexts = selection.clone();
    let namespaces = selection.clone();
    let bookmarks = selection.clone();
    let resources = move |current: &OsStr| {
        if current.to_string_lossy().starts_with('-') {
            return Vec::new();
        }
        let mut values = vec!["ctx".into(), "contexts".into()];
        values.extend(
            k8s::ALIASES
                .iter()
                .flat_map(|(alias, target)| [alias.to_string(), target.to_string()]),
        );
        values.extend(selection.resolved_config().aliases.into_keys());
        values.extend(selection.cluster_values(false));
        candidates(values, current)
    };
    super::Args::command()
        .mut_arg("context", |a| {
            a.add(ArgValueCompleter::new(move |current: &OsStr| {
                candidates(
                    contexts
                        .kubeconfig()
                        .map(|c| c.contexts.into_iter().map(|c| c.name).collect())
                        .unwrap_or_default(),
                    current,
                )
            }))
        })
        .mut_arg("namespace", |a| {
            a.add(ArgValueCompleter::new(move |current: &OsStr| {
                candidates(namespaces.cluster_values(true), current)
            }))
        })
        .mut_arg("bookmark", |a| {
            a.add(ArgValueCompleter::new(move |current: &OsStr| {
                candidates(bookmark_values(&bookmarks.resolved_config()), current)
            }))
        })
        .mut_arg("resource", |a| {
            a.add(ArgValueCompleter::new(resources.clone()))
        })
        .mut_arg("explicit_resource", |a| {
            a.add(ArgValueCompleter::new(resources))
        })
        .mut_subcommand("plugin", |mut cmd| {
            cmd = cmd.mut_subcommand("search", |sub| {
                sub.mut_arg("query", |arg| arg.value_hint(clap::ValueHint::Other))
            });
            for name in ["describe", "install", "update", "remove"] {
                let catalog = catalog.clone();
                cmd = cmd.mut_subcommand(name, |sub| {
                    sub.mut_arg(
                        if name == "describe" {
                            "plugin"
                        } else {
                            "plugins"
                        },
                        |arg| {
                            arg.add(ArgValueCompleter::new(move |current: &OsStr| {
                                candidates(
                                    plugin_values(name, current, catalog.as_deref()),
                                    current,
                                )
                            }))
                        },
                    )
                });
            }
            cmd
        })
}

fn plugin_values(command: &str, current: &OsStr, catalog: Option<&str>) -> Vec<String> {
    if matches!(command, "update" | "remove") {
        return plugin_install::managed_ids().unwrap_or_default();
    }
    let mut values = Vec::new();
    if let Some(snapshot) = plugin_catalog::cached_selected(catalog) {
        for plugin in &snapshot.catalog.plugins {
            if current.to_string_lossy().contains('@') {
                values.extend(
                    plugin
                        .versions
                        .iter()
                        .map(|v| format!("{}@{}", plugin.id, v.version))
                        .filter(|request| {
                            command != "install" || snapshot.catalog.select(request).is_ok()
                        }),
                );
            } else if command != "install" || snapshot.catalog.select(&plugin.id).is_ok() {
                values.push(plugin.id.clone());
            }
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_consumes_option_values_and_stops_at_subcommands() {
        for (words, context, path) in [
            (
                vec![
                    "sofka",
                    "--context",
                    "prod",
                    "--kubeconfig",
                    "space dir/config",
                    "-n",
                    "dev",
                ],
                Some("prod"),
                Some("space dir/config"),
            ),
            (
                vec!["sofka", "--context=prod", "--kubeconfig=file", "-A"],
                Some("prod"),
                Some("file"),
            ),
            (
                vec![
                    "sofka",
                    "--validate-plugin",
                    "--context=wrong",
                    "-n",
                    "--context=wrong",
                ],
                None,
                None,
            ),
            (
                vec![
                    "sofka",
                    "--filter",
                    "-l app=api",
                    "--bookmark",
                    "--context=wrong",
                    "--context",
                    "prod",
                ],
                Some("prod"),
                None,
            ),
            (vec!["sofka", "--filter", "--context=wrong"], None, None),
            (
                vec!["sofka", "-Anprod", "--context=prod"],
                Some("prod"),
                None,
            ),
            (
                vec![
                    "sofka",
                    "--context",
                    "prod",
                    "plugin",
                    "search",
                    "--context=wrong",
                ],
                Some("prod"),
                None,
            ),
            (vec!["sofka", "--", "--context=wrong"], None, None),
        ] {
            let words = words.into_iter().map(OsString::from).collect::<Vec<_>>();
            let actual = Selection::from_words(&words);
            assert_eq!(actual.context.as_deref(), context, "{words:?}");
            assert_eq!(actual.kubeconfig, path.map(PathBuf::from), "{words:?}");
        }
    }

    #[test]
    fn candidate_values_are_filtered_sorted_and_not_shell_code() {
        let actual = candidates(
            vec![
                "prod two".into(),
                "prod\nbad".into(),
                "prod one".into(),
                "dev".into(),
                "prod one".into(),
            ],
            OsStr::new("prod"),
        );
        let values: Vec<_> = actual
            .iter()
            .map(|c| c.get_value().to_str().unwrap())
            .collect();
        assert_eq!(values, ["prod one", "prod two"]);
    }

    #[test]
    fn bookmark_completion_candidates_include_non_empty_configured_names() {
        let cfg: sofka::config::Config = toml::from_str(
            r#"
[[bookmarks]]
name = "prod-api"
resource = "pods"

[[bookmarks]]
name = ""
resource = "pods"

[[bookmarks]]
name = "   "
resource = "pods"

[[bookmarks]]
name = "prod-db"
resource = "statefulsets"

[[bookmarks]]
name = "dev-pods"
resource = "pods"
"#,
        )
        .unwrap();
        let all = candidates(bookmark_values(&cfg), OsStr::new(""));
        let all_values: Vec<_> = all
            .iter()
            .map(|c| c.get_value().to_str().unwrap())
            .collect();
        assert_eq!(all_values, ["dev-pods", "prod-api", "prod-db"]);

        let actual = candidates(bookmark_values(&cfg), OsStr::new("prod"));
        let values: Vec<_> = actual
            .iter()
            .map(|c| c.get_value().to_str().unwrap())
            .collect();
        assert_eq!(values, ["prod-api", "prod-db"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_worker_kills_process_group_descendants_on_exit_and_timeout() {
        let dir = std::env::temp_dir().join(format!(
            "sofka-completion-pgid-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        for (case, exit_early) in [("normal-exit", true), ("timeout", false)] {
            let pid_file = dir.join(format!("{case}.pid"));
            let script = if exit_early {
                "sleep 30 >/dev/null 2>&1 </dev/null & echo $! > \"$PID_FILE\"; printf 'ok\\n'; exit 0"
            } else {
                "sleep 30 >/dev/null 2>&1 </dev/null & echo $! > \"$PID_FILE\"; sleep 30"
            };
            let mut command = tokio::process::Command::new("/bin/sh");
            command
                .args(["-c", script])
                .env("PID_FILE", &pid_file)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            configure_unix_worker(&mut command);
            let child = command.spawn().unwrap();
            let output = run_unix_worker(child, Duration::from_millis(300)).await;
            if exit_early {
                let output = output.expect("normal exit must return stdout");
                assert!(output.status.success(), "{case}: {:?}", output.status);
                assert_eq!(output.stdout, b"ok\n");
            } else {
                assert!(output.is_none(), "{case}: timeout must return None");
            }
            let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
                .expect("descendant pid file written")
                .trim()
                .parse()
                .unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                if unsafe { libc::kill(pid, 0) } == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{case}: descendant {pid} survived worker teardown"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unix_worker_does_not_hang_when_detached_grandchild_holds_stdout() {
        use std::io::Write as _;
        use std::os::unix::process::CommandExt as _;

        const ROLE_ENV: &str = "SOFKA_COMPLETION_DETACHED_ROLE";
        const MODE_ENV: &str = "SOFKA_COMPLETION_DETACHED_MODE";
        const TEST_NAME: &str =
            "completion::tests::unix_worker_does_not_hang_when_detached_grandchild_holds_stdout";

        match std::env::var(ROLE_ENV).as_deref() {
            Ok("grandchild") => {
                std::thread::sleep(Duration::from_secs(30));
                return;
            }
            Ok("worker") => {
                let mut grandchild = std::process::Command::new(std::env::current_exe().unwrap());
                grandchild
                    .args(["--exact", TEST_NAME, "--nocapture"])
                    .env(ROLE_ENV, "grandchild")
                    .stdin(Stdio::null())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::null());
                // SAFETY: `setsid` is async-signal-safe and detaches the
                // grandchild into its own session/process group.
                unsafe {
                    grandchild.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                #[allow(clippy::zombie_processes)]
                let spawned = grandchild.spawn().unwrap();
                let pid_file = std::env::var_os("PID_FILE").unwrap();
                std::fs::write(pid_file, spawned.id().to_string()).unwrap();
                if std::env::var(MODE_ENV).as_deref() == Ok("exit") {
                    let mut out = std::io::stdout();
                    let _ = out.write_all(b"ok\n");
                    let _ = out.flush();
                } else {
                    std::thread::sleep(Duration::from_secs(30));
                }
                return;
            }
            _ => {}
        }

        struct KillPid(Option<libc::pid_t>);
        impl Drop for KillPid {
            fn drop(&mut self) {
                if let Some(pid) = self.0 {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "sofka-completion-detached-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        for mode in ["exit", "timeout"] {
            let pid_file = dir.join(format!("{mode}.pid"));
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(ROLE_ENV, "worker")
                .env(MODE_ENV, mode)
                .env("PID_FILE", &pid_file)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            configure_unix_worker(&mut command);

            let start = std::time::Instant::now();
            let output = runtime.block_on(async {
                let child = command.spawn().unwrap();
                run_unix_worker(child, Duration::from_millis(400)).await
            });
            let elapsed = start.elapsed();

            let _cleanup = KillPid(
                std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|s| s.trim().parse::<libc::pid_t>().ok()),
            );
            assert!(
                output.is_none(),
                "{mode}: escaped grandchild holding stdout must abort read and return None"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "{mode}: run_unix_worker hung waiting for detached stdout: {elapsed:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
