//! sofka — a Kubernetes TUI, reimagined in Rust.
//!
//! A from-scratch reimagining of k9s built on kube-rs + ratatui, async-first.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result};
use clap::Parser;
use crossterm::event::{Event, KeyEventKind};
use futures_util::StreamExt;
use tokio::sync::mpsc;

use sofka::app::App;
use sofka::k8s::Cluster;
use sofka::{
    altscroll, app, applog, config, diagnostics, fleet, k8s, keymap, nsmem, providers, sortmem,
    store, terminal, theme, thresholds, ui, views,
};

mod completion;
mod terminal_title;

const EVENT_CHANNEL_CAP: usize = 4096;
/// Maximum queued cluster/background messages drained in a single event-loop
/// turn so bursty watches or log floods never starve keyboard input or redraws.
const MAX_MSG_BATCH: usize = 256;

/// sofka: navigate, observe, and inspect your Kubernetes clusters.
#[derive(Parser, Debug)]
#[command(name = "sofka", version, about)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Resource to open on launch (alias/plural/kind), e.g. pods, svc, dp.
    /// Use ctx or contexts to choose a context before connecting.
    /// Defaults to config `default_resource`, then "pods".
    resource: Option<String>,

    /// Explicit resource name, including names such as `plugin` or `completion`.
    #[arg(
        long = "resource",
        value_name = "RESOURCE",
        conflicts_with = "resource"
    )]
    explicit_resource: Option<String>,

    /// Namespace to start in.
    #[arg(short, long)]
    namespace: Option<String>,

    /// Opt into experimental native descriptions using deskribe (also configurable).
    #[arg(long)]
    experimental_describe: bool,

    /// Start across all namespaces.
    #[arg(short = 'A', long)]
    all_namespaces: bool,

    /// Kubeconfig context to start in (defaults to the current context).
    #[arg(long)]
    context: Option<String>,

    /// Path to the kubeconfig file (sets $KUBECONFIG for the whole session,
    /// including kubectl shell-outs).
    #[arg(long, value_name = "PATH")]
    kubeconfig: Option<PathBuf>,

    /// Allow X.509 v1 client certificates for this run. Does not disable server checks.
    #[arg(long)]
    allow_v1_client_cert: bool,

    /// Disable TLS session resumption for this run, including context changes.
    #[arg(long)]
    no_tls_resumption: bool,

    /// Disable every action that could modify the cluster (delete, edit,
    /// scale, shell, plugins, …). Overrides the config `readonly` option,
    /// including per-cluster/per-context overrides, for the whole session.
    #[arg(long, conflicts_with = "write")]
    readonly: bool,

    /// Force write mode, overriding any config `readonly` option for the
    /// whole session.
    #[arg(long)]
    write: bool,

    /// Connect, run discovery, print a summary, and exit (no TUI). Useful for
    /// verifying cluster connectivity in CI or a headless shell.
    #[arg(long)]
    check: bool,

    /// Render a single frame of the resource view to stdout and exit (no TTY
    /// needed). Lets you eyeball the UI headlessly.
    #[arg(long)]
    snapshot: bool,

    /// Validate a plugin package without executing it or connecting to a cluster.
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath, conflicts_with_all = ["check", "snapshot", "info", "validate_plugin_report"])]
    validate_plugin: Option<PathBuf>,

    /// Validate and render a versioned plugin JSON report without a cluster.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["check", "snapshot", "info"])]
    validate_plugin_report: Option<PathBuf>,

    /// Deprecated alias for `sofka info --offline`.
    #[arg(long)]
    info: bool,

    /// Run a core plugin's adapter: read a plugin request on stdin, write its
    /// report on stdout. sofka spawns itself with this; it is not a user-facing
    /// entry point, which is why it is hidden from `--help`.
    #[arg(long, value_name = "NAME", hide = true)]
    plugin_adapter: Option<String>,
}

#[derive(clap::Subcommand, Debug, Clone)]
enum Command {
    /// Print a shell completion script without connecting to a cluster.
    Completion {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Print runtime diagnostics and exit: version and build, config sources,
    /// context/cluster/API server, discovery and Metrics API status, request
    /// latency, logging, and the directories sofka uses.
    ///
    /// Connects to the cluster (briefly) unless `--offline`. Identifiers,
    /// paths, and counts only — never credentials, tokens, or Secret values.
    Info(InfoArgs),
    /// Find, install, update, list, and remove reviewed plugin packages.
    Plugin(sofka::plugin_cli::PluginArgs),
    /// Convert another tool's configuration into sofka config files.
    Import(sofka::k9s_import::ImportArgs),
    /// Check GitHub for a newer sofka release and print how to upgrade.
    /// Never downloads or installs anything.
    CheckUpdate,
}

#[derive(clap::Args, Debug, Clone, Default)]
struct InfoArgs {
    /// Report only what can be known without a cluster: build, config sources,
    /// kubeconfig context, logging, and directories.
    #[arg(long)]
    offline: bool,
}

/// Heap profiling build (`--features dhat-heap`). dhat replaces the global
/// allocator and writes `dhat-heap.json` when `_profiler` drops, so the guard
/// has to outlive the whole run — hence the binding in `main` rather than a
/// helper. Attributes RSS to a call site, which is the only way to check the
/// memory claims against reality rather than arithmetic.
#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() -> Result<()> {
    #[cfg(unix)]
    {
        let argv: Vec<_> = std::env::args_os().collect();
        if argv
            .get(1)
            .is_some_and(|arg| arg == sofka::k8s::EXEC_DETACHED_ARG)
        {
            let error = sofka::k8s::run_detached(argv.get(3..).unwrap_or_default());
            eprintln!("sofka: cannot run exec auth plugin: {error}");
            std::process::exit(127);
        }
    }
    // Inspect NO_PROXY without mutating the environment so child processes keep
    // their original settings; warnings are reported by `run_main` so
    // completion output stays clean.
    let proxy_warnings = sofka::k8s::check_no_proxy_env();
    // Run completion before detaching exec plugins: the completion worker
    // starts its own session/process group killed as `-pgid`, so its exec
    // credential helpers must remain in that group instead of calling `setsid`.
    if completion::try_complete() {
        return Ok(());
    }
    #[cfg(unix)]
    if let Ok(exe) = std::env::current_exe() {
        sofka::k8s::detach_exec_plugins(exe);
    }
    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::new_heap();

    let args = Args::parse();
    if let Some(Command::Completion { shell }) = &args.command {
        use std::io::Write;

        let mut script = Vec::new();
        completion::write_registration(*shell, &mut script)?;
        return std::io::stdout()
            .lock()
            .write_all(&script)
            .context("writing shell completion script");
    }
    // `--kubeconfig`: export for the whole process so every kubeconfig read
    // (kube-rs config inference, context listing/switching, `--info`) and
    // every kubectl shell-out sees the same file.
    // SAFETY: single-threaded here — the tokio runtime only spawns below.
    if let Some(path) = &args.kubeconfig {
        unsafe { std::env::set_var("KUBECONFIG", path) };
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting tokio runtime")?;
    let result = runtime.block_on(run_main(args, proxy_warnings));
    // Bound teardown so a wedged `spawn_blocking` task cannot hang exit forever.
    runtime.shutdown_timeout(Duration::from_millis(500));
    result
}

impl Args {
    fn resource(&self) -> Option<&str> {
        self.explicit_resource
            .as_deref()
            .or(self.resource.as_deref())
    }

    /// The resource a session opens on: the CLI wins over the configured
    /// default, and `--resource` is as much the CLI as the positional is.
    fn launch_resource(&self, default: Option<&str>) -> String {
        self.resource().or(default).unwrap_or("pods").to_string()
    }

    fn launch_namespace(&self) -> Option<String> {
        if self.all_namespaces {
            Some(String::new())
        } else {
            self.namespace.clone()
        }
    }

    fn validate_picker_context(&self, contexts: &[String]) -> Result<()> {
        if let Some(name) = &self.context {
            anyhow::ensure!(
                contexts.contains(name),
                "context '{name}' not found in kubeconfig"
            );
        }
        Ok(())
    }

    /// A `--kubeconfig` file that no longer exists (for example, one removed
    /// with a torn-down temporary cluster) can never connect, so fail before
    /// the terminal UI starts instead of opening a disconnected session.
    fn validate_kubeconfig(&self) -> Result<()> {
        let Some(path) = &self.kubeconfig else {
            return Ok(());
        };
        match std::fs::metadata(path) {
            Ok(metadata) => anyhow::ensure!(
                metadata.is_file(),
                "kubeconfig is not a file: {}",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                anyhow::bail!("kubeconfig file not found: {}", path.display())
            }
            Err(error) => {
                return Err(anyhow::Error::new(error)
                    .context(format!("checking kubeconfig {}", path.display())));
            }
        }
        Ok(())
    }

    fn context_picker(&self) -> Result<bool> {
        let picker = matches!(self.resource(), Some("ctx" | "contexts"));
        anyhow::ensure!(
            !picker || !(self.check || self.snapshot),
            "ctx and contexts require interactive mode; remove --check or --snapshot"
        );
        Ok(picker)
    }
}

async fn run_main(args: Args, proxy_warnings: Vec<String>) -> Result<()> {
    // Before anything else: an adapter run owns stdout for its report and must
    // never load config, connect, or touch the terminal.
    if let Some(name) = &args.plugin_adapter {
        return match name.as_str() {
            "sanitize" => {
                sofka::sanitize::run(args.allow_v1_client_cert, args.no_tls_resumption).await
            }
            other => Err(anyhow::anyhow!("unknown core plugin adapter '{other}'")),
        };
    }
    if let Some(dir) = &args.validate_plugin {
        let commands = sofka::plugins::read_package(dir).map_err(anyhow::Error::msg)?;
        for command in commands {
            sofka::plugins::available(&command).map_err(anyhow::Error::msg)?;
            println!("valid plugin: {}", command.name);
        }
        return Ok(());
    }
    if let Some(path) = &args.validate_plugin_report {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take((sofka::plugins::MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        for line in sofka::plugins::render_report(&bytes).map_err(anyhow::Error::msg)? {
            println!("{line}");
        }
        return Ok(());
    }
    if let Some(Command::Import(import)) = &args.command {
        return sofka::k9s_import::run(import).map_err(anyhow::Error::msg);
    }
    if let Some(Command::Plugin(plugin)) = &args.command {
        return sofka::plugin_cli::run(plugin)
            .await
            .map_err(anyhow::Error::msg);
    }
    if let Some(Command::CheckUpdate) = &args.command {
        let release = sofka::update::check(true)
            .await
            .map_err(anyhow::Error::msg)?;
        for line in check_update_lines(&release, sofka::update::InstallMethod::current()) {
            println!("{}", diagnostics::printable(&line));
        }
        return Ok(());
    }

    let (loader, mut config_warnings) = config::ConfigLoader::load();

    // Logging starts before the first cluster request, so the base config
    // decides it — a per-cluster override would arrive too late to record the
    // connection it belongs to.
    let base = loader.resolve_read_only("", "").config;
    start_logging(&base.logging, &mut config_warnings);
    for w in proxy_warnings {
        eprintln!("warning: {}", diagnostics::printable(&w));
        sofka::log_warn!("proxy.no_proxy", warning = w);
        config_warnings.push(w);
    }

    // `sofka info` (and the deprecated `--info`): report and exit.
    if let Some(info) = info_request(&args) {
        let result = run_info(&info, &args, &loader, &mut config_warnings).await;
        applog::shutdown();
        return result;
    }

    if let Err(error) = args.validate_kubeconfig() {
        applog::shutdown();
        return Err(error);
    }
    let mut context_picker = args.context_picker()?;

    // Connect before taking over the terminal so errors are readable. An
    // unreachable current context isn't fatal for the interactive TUI: start
    // in the context picker instead (k9s behavior). Headless modes still exit
    // with the error, since there is no picker to fall back to.
    let (mut cluster, connect_error) = if context_picker {
        if args.context.is_some() {
            args.validate_picker_context(&Cluster::list_contexts().map_err(anyhow::Error::msg)?)?;
        }
        (Cluster::disconnected(args.context.as_deref()), None)
    } else {
        eprintln!("Connecting to cluster…");
        let connect = || async {
            match args.context.as_deref() {
                Some(name) => {
                    Cluster::connect_context(
                        name,
                        args.allow_v1_client_cert,
                        args.no_tls_resumption,
                    )
                    .await
                }
                None => Cluster::connect(args.allow_v1_client_cert, args.no_tls_resumption).await,
            }
        };
        let mut connected = connect().await;
        // The terminal is still ours, so an exec plugin that wants an MFA
        // code can ask for it here instead of failing.
        if let Err(e) = &connected
            && k8s::exec_needs_input(e.as_ref()).is_some()
            && std::io::IsTerminal::is_terminal(&std::io::stdin())
        {
            eprintln!("The exec auth plugin needs input; running it on this terminal…");
            match k8s::authenticate_interactively(args.context.as_deref()).await {
                Ok(()) => connected = connect().await,
                Err(auth) => eprintln!(
                    "\x1b[33mwarning:\x1b[0m authentication failed: {}",
                    diagnostics::printable(&format!("{auth:#}"))
                ),
            }
        }
        match connected {
            Ok(c) => (c, None),
            Err(e) if args.check || args.snapshot => {
                eprintln!(
                    "\x1b[31merror:\x1b[0m {}",
                    diagnostics::printable(&format!("{e:#}"))
                );
                applog::shutdown();
                std::process::exit(1);
            }
            Err(e) if e.is::<k8s::MissingCurrentContext>() => {
                context_picker = true;
                (Cluster::disconnected(None), None)
            }
            Err(e) => {
                eprintln!(
                    "\x1b[33mwarning:\x1b[0m {}",
                    diagnostics::printable(&format!("{e:#}"))
                );
                (
                    Cluster::disconnected(args.context.as_deref()),
                    Some(format!("{e:#}")),
                )
            }
        }
    };
    cluster.allow_v1_client_cert = args.allow_v1_client_cert;
    cluster.no_tls_resumption = args.no_tls_resumption;
    for w in cluster
        .discovery_fallback
        .iter()
        .chain(&cluster.discovery_warnings)
    {
        eprintln!("\x1b[33mwarning:\x1b[0m {}", diagnostics::printable(w));
    }
    // Per-cluster/per-context override files merge over the base config.
    let resolved = loader.resolve(&cluster.context, &cluster.cluster_name);

    if args.check {
        for w in &resolved.warnings {
            eprintln!("warning: {}", diagnostics::printable(w));
        }
        let cfg = resolved.config;
        cluster.set_user_aliases(&cfg.aliases);
        let namespaces = cluster.namespaces().await.map(|ns| ns.len());
        let resource = args.launch_resource(cfg.default_resource.as_deref());
        let namespace = starting_namespace(
            &args,
            &cfg,
            &cluster.context,
            Some(cluster.default_namespace.clone()),
        );
        let probe = cluster
            .probe_watch(&resource, &namespace, diagnostics::WATCH_PROBE_TIMEOUT)
            .await;
        for line in check_summary_lines(&cluster, &namespaces, &resource, &namespace, &probe) {
            println!("{line}");
        }
        applog::shutdown();
        return Ok(());
    }

    // Install the initial color skin before anything renders. Auto-detecting
    // dark/light mode queries the terminal directly, so it must run before
    // ratatui switches to the alternate screen. A skin named by an override
    // file for the starting context wins over the base/auto-detected skin,
    // but only the base skin becomes the session skin, so switching away
    // from an overridden context falls back correctly.
    let session_skin = loader
        .resolve_read_only("", "")
        .config
        .skin
        .name
        .unwrap_or_else(|| theme::auto_skin_name().to_string());
    let initial_skin = resolved
        .skin_override
        .clone()
        .unwrap_or_else(|| session_skin.clone());
    theme::init(theme::resolve_skin(
        Some(&initial_skin),
        &resolved.config.skin.colors,
    ));

    // Decoded Secret values a crashed session left in the temp directory.
    std::thread::spawn(app::sweep_abandoned_secret_edits);
    let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAP);
    let panic_tx = tx.clone();
    let mut app = App::new(cluster, tx);
    app.native_describe_override = args.experimental_describe;
    app.config = loader;
    match sofka::state_writer::StateWriter::new(app.tx.clone()) {
        Ok(writer) => app.state_writer = Some(writer),
        Err(e) => {
            eprintln!(
                "warning: {}; state writes will run synchronously",
                diagnostics::printable(&e)
            );
            config_warnings.push(e);
        }
    }
    // Fleet marks (`space` in `:ctx`) persist under the state dir, overlaying
    // the `[fleet] contexts` config list across restarts.
    let fleet_marks_path = fleet::FleetMarks::default_path();
    app.fleet_marks = fleet::FleetMarks::load(&fleet_marks_path);
    app.fleet_marks_path = Some(fleet_marks_path);
    // Remembered sort columns (`S`/`I`/header clicks) persist the same way,
    // restored per kind on every view start.
    let sort_memory_path = sortmem::SortMemory::default_path();
    app.sort_memory = sortmem::SortMemory::load(&sort_memory_path);
    app.sort_memory_path = Some(sort_memory_path);
    app.load_cached_release(&sofka::update::cache_path());
    // The last namespace picked per context persists too, so a relaunch (or
    // a `:ctx` switch back) lands where you left off.
    let namespace_memory_path = nsmem::NamespaceMemory::default_path();
    app.namespace_memory = nsmem::NamespaceMemory::load(&namespace_memory_path);
    app.namespace_memory_path = Some(namespace_memory_path);
    // Kubeconfig contexts are stable for the session; cache them once so the
    // palette can complete `:ctx <name>` without re-reading the file per keystroke.
    match Cluster::list_contexts() {
        Ok(contexts) => app.all_contexts = contexts,
        Err(e) => {
            eprintln!("warning: {}", diagnostics::printable(&e));
            config_warnings.push(e);
        }
    }
    // CLI flags pin the mode for the whole session; otherwise config decides,
    // re-resolved per context on every `:ctx` switch.
    app.readonly_override = match (args.readonly, args.write) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    };
    app.session_skin = Some(session_skin);
    app.active_skin = Some(initial_skin);

    let prefer_context_namespace = resolved.config.prefer_context_namespace;
    let default_namespace = resolved.config.default_namespace.clone();
    let default_resource = resolved.config.default_resource.clone();

    let applied = app.apply_config(resolved, app::ConfigApplyMode::Startup);
    // Keep initial-load validation problems visible in-app (`:config`), not
    // just on the stderr that the alternate screen is about to cover.
    for w in &applied.warnings {
        eprintln!("warning: {}", diagnostics::printable(w));
    }
    config_warnings.extend(applied.warnings);
    app.config_warnings = config_warnings;

    let launch_namespace = args.launch_namespace();
    app.namespace = nsmem::resolve_namespace(
        launch_namespace.clone(),
        prefer_context_namespace,
        app.cluster.context_namespace.as_deref(),
        app.namespace_memory.get(&app.cluster.context),
        default_namespace.as_deref(),
        &app.cluster.default_namespace,
    );
    let resource = args.launch_resource(default_resource.as_deref());
    match &connect_error {
        // No cluster to watch — open the context picker over the empty table;
        // a successful pick connects and lands on the default resource.
        Some(err) => app.start_disconnected(err, launch_namespace),
        None if context_picker => app.start_context_picker(launch_namespace),
        None => {
            app.switch_kind(&resource);
            app.start_autostart_forwards();
        }
    }
    // View config problems must be visible inside the TUI, not only on the
    // (about-to-be-hidden) stderr.
    if let Some(w) = applied.view_warnings.first() {
        app.flash = w.clone();
        app.flash_err = true;
    }
    app.flash_config_warnings();
    app.flash_discovery_warnings();

    if args.snapshot {
        let result = snapshot(&mut app, &mut rx).await;
        applog::shutdown();
        return result;
    }

    if app.update_check {
        app.start_update_check(false);
    }
    let panic_guard = PanicHookGuard::save_current();
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = ratatui::try_restore();
            applog::shutdown();
            return Err(error).context("initializing terminal");
        }
    };
    if app.wants_mouse_capture() {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
    }
    install_panic_hook(panic_tx);
    let (result, teardown) = match run(&mut terminal, &mut app, &mut rx).await {
        Ok(teardown) => (Ok(()), teardown),
        Err(error) => (Err(error), TerminalTeardown::Restore),
    };
    restore_terminal(terminal, teardown);
    // Uninstall our TUI panic hook (and drop its `panic_tx` clone) now that
    // the terminal is back to normal.
    drop(panic_guard);
    app.stop_all_port_forwards();
    // Still inside the runtime, so this actually completes — a spawned delete
    // would not, and the helper pod would sit out its TTL holding the volume.
    let _ = tokio::time::timeout(Duration::from_secs(5), app.shutdown_pvc_helper()).await;
    if let Some(error) = app.journal.shutdown() {
        eprintln!("warning: {}", diagnostics::printable(&error));
    }
    sofka::log_info!("shutdown", quit = app.should_quit);
    applog::shutdown();
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalTeardown {
    /// Terminal modes are still active (or owned in the foreground) and must
    /// be restored before async cleanup runs.
    Restore,
    /// Terminal was already released before job-control stop and termination
    /// arrived while out of the foreground; do not write restore escapes or
    /// mutate termios while backgrounded.
    #[cfg_attr(not(unix), allow(dead_code))]
    AlreadyReleased,
}

fn restore_terminal(terminal: ratatui::DefaultTerminal, teardown: TerminalTeardown) {
    if teardown == TerminalTeardown::AlreadyReleased {
        // `ratatui::Terminal::drop` writes `cursor::Show` to stdout when
        // `hidden_cursor` is set; skip its Drop so a backgrounded process
        // exiting on SIGTERM/SIGHUP never writes escape sequences to the shell.
        std::mem::forget(terminal);
        return;
    }
    // Restore the terminal BEFORE awaiting async cleanup so a slow or hung
    // helper-pod delete never leaves the shell trapped in raw mode or alt screen.
    // Disable mouse capture before leaving the alternate screen so the shell
    // never sees mouse-report sequences (harmless if capture was never enabled).
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
    terminal_title::clear();
    ratatui::restore();
    // `restore()` leaves the alternate screen but never re-shows the cursor
    // that `draw` hid, so without this the user's shell prompt has no cursor.
    let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::Show);
    drop(terminal);
}

type PanicHook = std::sync::Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send>;

/// Restores the panic hook installed before TUI initialization on drop so
/// normal teardown (or a failed `ratatui::try_init`) never leaves our TUI
/// panic hook or its `mpsc::Sender` installed.
struct PanicHookGuard {
    restore: Option<PanicHook>,
}

impl PanicHookGuard {
    fn save_current() -> Self {
        let orig: PanicHook = std::sync::Arc::from(std::panic::take_hook());
        let forward = std::sync::Arc::clone(&orig);
        std::panic::set_hook(Box::new(move |info| forward(info)));
        Self {
            restore: Some(orig),
        }
    }
}

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        if let Some(orig) = self.restore.take() {
            std::panic::set_hook(Box::new(move |info| orig(info)));
        }
    }
}

/// Route background-task panics into the TUI instead of through ratatui's
/// restore. Tokio catches a panic in a spawned task and the process survives —
/// but ratatui's hook has already torn the terminal down by then, leaving a
/// live TUI drawing into the primary screen with raw mode off and no usable
/// input. Report those as an in-app error flash and keep the terminal alone.
/// A main-thread panic is fatal, so there the ratatui hook (restore + default
/// report) is right; we only add the cursor it forgets.
///
/// Must be installed after `ratatui::try_init()` so the previous hook is ratatui's.
fn install_panic_hook(tx: mpsc::Sender<store::Msg>) {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some("main") {
            // Mouse capture must go first: ratatui's restore leaves the
            // alternate screen, and stray mouse reports would land in the
            // shell after a crash.
            let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
            terminal_title::clear();
            prev(info);
            let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::Show);
        } else {
            let _ = tx.try_send(store::Msg::Panic(info.to_string()));
        }
    }));
}

/// Populate the store from the watch for a short window, then render one frame
/// to an in-memory backend and print it. Headless UI smoke test.
async fn snapshot(app: &mut App, rx: &mut mpsc::Receiver<store::Msg>) -> Result<()> {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Some(msg)) => app.handle_msg(msg),
            Ok(None) => break,
            Err(_) => {} // keep polling until the deadline (let metrics arrive)
        }
    }

    let mut terminal = Terminal::new(TestBackend::new(120, 32))?;
    terminal.draw(|f| ui::draw(f, app))?;
    let buffer = terminal.backend().buffer().clone();
    for y in 0..buffer.area.height {
        let mut line = String::new();
        for x in 0..buffer.area.width {
            line.push_str(buffer[(x, y)].symbol());
        }
        println!("{}", diagnostics::printable(line.trim_end()));
    }
    Ok(())
}

/// Emit a queued OSC 52 clipboard escape sequence on the main terminal loop
/// so it never races ratatui's synchronized frame writes.
fn emit_osc52(seq: &str) {
    let _ = crossterm::execute!(std::io::stdout(), crossterm::style::Print(seq));
}

/// Emit the configured bell + desktop-notification sequences for a `:notify`
/// event (see [`config::NotifyConfig`] and `app::notify::notification_sequence`).
fn ring_notification(text: &str, cfg: &config::NotifyConfig) {
    let seq = app::notification_sequence(text, cfg);
    if !seq.is_empty() {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::style::Print(seq));
    }
}

/// Which diagnostics report the CLI asked for, if any. The `--info` flag is
/// the deprecated spelling and keeps its documented contract: no connection.
fn info_request(args: &Args) -> Option<InfoArgs> {
    match &args.command {
        Some(Command::Info(info)) => Some(info.clone()),
        Some(
            Command::Plugin(_)
            | Command::Import(_)
            | Command::Completion { .. }
            | Command::CheckUpdate,
        ) => None,
        None if args.info => Some(InfoArgs { offline: true }),
        None => None,
    }
}

/// Start the structured log, turning a failure into a warning rather than a
/// failed launch: a log sofka cannot write is not a reason to refuse to run.
fn start_logging(cfg: &config::LoggingConfig, warnings: &mut Vec<String>) {
    for w in config::logging_warnings(cfg) {
        eprintln!("warning: {}", diagnostics::printable(&w));
        warnings.push(w);
    }
    let (level, env_warning) = applog::resolve_level(&cfg.level);
    if let Some(w) = env_warning {
        eprintln!("warning: {}", diagnostics::printable(&w));
        warnings.push(w);
    }
    if let Err(e) = applog::init(level, cfg.path(), cfg.max_bytes()) {
        eprintln!("warning: {}", diagnostics::printable(&e));
        warnings.push(e);
        return;
    }
    sofka::log_info!(
        "startup",
        version = diagnostics::VERSION,
        build = diagnostics::build_line(),
        logging = level.as_str()
    );
}

/// Format the `--check` summary lines, redacting credentials and neutralizing
/// control/escape/bidirectional characters from cluster or kubeconfig values.
fn check_summary_lines(
    cluster: &Cluster,
    namespaces: &std::result::Result<usize, impl std::fmt::Display>,
    resource: &str,
    namespace: &str,
    probe: &k8s::WatchProbe,
) -> Vec<String> {
    let mut lines = vec![
        "✓ connected".to_string(),
        format!("  context:    {}", cluster.context),
        format!("  cluster:    {}", cluster.cluster_name),
        format!("  server:     {}", cluster.cluster_url),
        format!(
            "  k8s rev:    {}",
            if cluster.server_version.is_empty() {
                "unknown"
            } else {
                &cluster.server_version
            }
        ),
        format!("  namespace:  {}", cluster.default_namespace),
        format!(
            "  kinds:      {} resource types discovered",
            cluster.catalog.len()
        ),
    ];
    let not_read = cluster.discovery_warnings.len();
    if not_read > 0 {
        let noun = if not_read == 1 { "group" } else { "groups" };
        lines.push(format!(
            "  not read:   {not_read} API {noun}. Refer to the warnings above."
        ));
    }
    for alias in ["pods", "po", "dp", "svc", "no", "ns", "cm"] {
        match cluster.resolve(alias) {
            Some(k) => lines.push(format!(
                "  resolve {alias:<5} → {} (namespaced={})",
                k.title(),
                k.namespaced
            )),
            None => lines.push(format!("  resolve {alias:<5} → <unresolved>")),
        }
    }
    match namespaces {
        Ok(count) => lines.push(format!("  namespaces: {count}")),
        Err(e) => lines.push(format!("  namespaces: error: {e}")),
    }
    lines.push(format!(
        "  watch:      {resource} in {}",
        if namespace.is_empty() {
            "all namespaces"
        } else {
            namespace
        }
    ));
    lines.extend(diagnostics::watch_probe_lines(
        probe,
        resource,
        diagnostics::WATCH_PROBE_TIMEOUT,
    ));
    lines
        .into_iter()
        .map(|line| diagnostics::printable(&line))
        .collect()
}

/// `sofka info`: runtime diagnostics to stdout.
///
/// Connects briefly unless `--offline`, because discovery and Metrics API
/// status are the half of this report you cannot get from disk. A failed
/// connection is reported and the rest of the report still prints — the
/// command's job is to explain a broken setup, not to fail with it.
///
/// Emits identifiers, paths, and counts only; every value that could carry a
/// credential is redacted first.
fn check_update_lines(
    release: &sofka::update::Release,
    method: sofka::update::InstallMethod,
) -> Vec<String> {
    let lines = if release.is_newer() {
        vec![
            format!(
                "sofka v{} is available (running v{})",
                release.version,
                diagnostics::VERSION
            ),
            format!("  notes:   {}", release.url),
            format!("  upgrade: {}", method.upgrade_hint(release)),
        ]
    } else {
        vec![format!(
            "sofka v{} is up to date (latest release: v{})",
            diagnostics::VERSION,
            release.version
        )]
    };
    lines
        .into_iter()
        .map(|line| diagnostics::printable(&line))
        .collect()
}

async fn run_info(
    info: &InfoArgs,
    args: &Args,
    loader: &config::ConfigLoader,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let cluster = if info.offline {
        None
    } else {
        eprintln!("Connecting to cluster…");
        match args.context.as_deref() {
            Some(name) => {
                Cluster::connect_context(name, args.allow_v1_client_cert, args.no_tls_resumption)
                    .await
            }
            None => Cluster::connect(args.allow_v1_client_cert, args.no_tls_resumption).await,
        }
        .inspect_err(|e| {
            eprintln!(
                "\x1b[33mwarning:\x1b[0m {}",
                diagnostics::printable(&format!("{e:#}"))
            )
        })
        .ok()
    };

    // Identity comes from the live connection when there is one, and from the
    // kubeconfig otherwise, so the config-source section resolves the same
    // per-cluster overrides the TUI would.
    let (context, cluster_name, server) = match &cluster {
        Some(c) => (
            c.context.clone(),
            c.cluster_name.clone(),
            c.cluster_url.clone(),
        ),
        None => k8s::context_info(args.context.as_deref())
            .unwrap_or_else(|| ("(none)".into(), String::new(), String::new())),
    };

    let resolved = loader.resolve(&context, &cluster_name);
    warnings.extend(resolved.warnings.clone());
    let cfg = resolved.config;

    // Exactly what a launch with these flags would open, so the probe below
    // exercises the view the user would actually land on.
    let resource = args.launch_resource(cfg.default_resource.as_deref());
    let namespace = starting_namespace(
        args,
        &cfg,
        &context,
        cluster
            .as_ref()
            .map(|c| c.default_namespace.clone())
            .or_else(|| k8s::context_namespace(&context)),
    );

    let mut lines = diagnostics::version_lines();

    lines.push(String::new());
    lines.extend(sofka::update::report_lines(
        sofka::update::cached(&sofka::update::cache_path()).as_ref(),
        cfg.update_check.unwrap_or(true),
        sofka::update::InstallMethod::current(),
    ));

    lines.push(String::new());
    lines.push("Cluster".into());
    lines.push(format!(
        "  connected:   {}",
        match &cluster {
            Some(_) => "yes",
            None if info.offline => "not attempted (--offline)",
            None => "no",
        }
    ));
    lines.push(format!(
        "  context:     {}",
        diagnostics::safe_or(&context, "(none)")
    ));
    lines.push(format!(
        "  cluster:     {}",
        diagnostics::safe_or(&cluster_name, "(unknown)")
    ));
    lines.push(format!(
        "  api server:  {}",
        diagnostics::safe_or(&server, "(unknown)")
    ));
    if let Some(cluster) = &cluster {
        lines.push(format!(
            "  k8s rev:     {}",
            diagnostics::safe_or(&cluster.server_version, "(unknown)")
        ));
        lines.push(format!(
            "  discovery:   {} resource kinds",
            cluster.catalog.len()
        ));
        for warning in cluster
            .discovery_fallback
            .iter()
            .chain(&cluster.discovery_warnings)
        {
            lines.push(format!("    • {}", diagnostics::safe(warning)));
        }
        lines.push(format!(
            "  metrics API: {}",
            if cluster.resolve("pods.metrics.k8s.io").is_some() {
                "discovered (metrics.k8s.io)"
            } else {
                "not installed"
            }
        ));
    }
    lines.push(format!(
        "  namespace:   {}",
        if namespace.is_empty() {
            "(all)"
        } else {
            &namespace
        }
    ));

    // Section order matches `:info` so the two reports can be read against
    // each other. A headless report has no session to count watches over, so
    // it runs one instead: the same watch a launch would open, which is the
    // failure this command exists to explain.
    lines.push(String::new());
    lines.push("Watch health".into());
    match &cluster {
        Some(cluster) => {
            lines.push(format!(
                "  probe:       {resource} in {}",
                if namespace.is_empty() {
                    "all namespaces"
                } else {
                    &namespace
                }
            ));
            let probe = cluster
                .probe_watch(&resource, &namespace, diagnostics::WATCH_PROBE_TIMEOUT)
                .await;
            lines.extend(diagnostics::watch_probe_lines(
                &probe,
                &resource,
                diagnostics::WATCH_PROBE_TIMEOUT,
            ));
        }
        None if info.offline => lines.push("  not probed (--offline)".into()),
        None => lines.push("  not probed — no connection".into()),
    }

    let latency = diagnostics::latency_lines();
    if !latency.is_empty() {
        lines.push(String::new());
        lines.extend(latency);
    }

    lines.push(String::new());
    lines.extend(diagnostics::config_source_lines(
        loader,
        &context,
        &cluster_name,
    ));

    lines.push(String::new());
    lines.push("Active config".into());
    lines.push(format!(
        "  skin:       {}",
        cfg.skin.name.as_deref().unwrap_or("auto")
    ));
    lines.push(format!("  readonly:   {}", cfg.readonly));
    lines.push(format!("  aliases:    {}", cfg.aliases.len()));
    lines.push(diagnostics::named_line(
        "plugins",
        cfg.plugins.iter().map(|p| p.name.as_str()),
        cfg.plugins.len(),
    ));
    lines.push(diagnostics::named_line(
        "views",
        cfg.views.keys().map(String::as_str),
        cfg.views.len(),
    ));
    lines.push(format!("  bookmarks:  {}", cfg.bookmarks.len()));
    lines.push(format!("  guardrails: {}", cfg.guardrails.len()));

    lines.push(String::new());
    lines.extend(diagnostics::logging_lines());

    lines.push(String::new());
    lines.extend(diagnostics::directory_lines());

    config::mouse_scroll_lines(cfg.mouse_scroll_lines, warnings);
    warnings.extend(cfg.validation_warnings());
    let effective_keymap = match keymap::Keymap::compile(&cfg.keys) {
        Ok(map) => {
            warnings.extend(map.warnings().iter().cloned());
            map
        }
        Err(errors) => {
            warnings.extend(errors);
            keymap::Keymap::default()
        }
    };
    warnings.extend(keymap::hidden_bindings(
        &effective_keymap,
        &cfg.plugins,
        &cfg.bookmarks,
        &cfg.workspaces,
    ));
    warnings.extend(
        views::compile(&cfg.views)
            .1
            .into_iter()
            .chain(thresholds::compile(&cfg.thresholds).1)
            .chain(cfg.node_roles.compile().1)
            .chain(providers::compile(cfg.providers.logs.as_ref()).1)
            .chain(providers::compile_link(cfg.providers.logs.as_ref()).1)
            .chain(providers::compile_metrics(cfg.providers.metrics.as_ref()).1)
            .chain(cfg.context_badge.compile().1)
            .chain(theme::validate_skin(
                resolved
                    .skin_override
                    .as_deref()
                    .or(cfg.skin.name.as_deref()),
                &cfg.skin.colors,
            ))
            .chain(theme::validate_cursor_style(cfg.skin.cursor.as_deref())),
    );
    lines.push(String::new());
    lines.extend(diagnostics::warning_lines(warnings));

    for line in lines {
        println!("{}", diagnostics::printable(&line));
    }
    Ok(())
}

/// The namespace a launch with these flags would start in, resolved the same
/// way the TUI resolves it, with the configured namespace policy.
/// Empty means all namespaces.
fn starting_namespace(
    args: &Args,
    cfg: &config::Config,
    context: &str,
    kubeconfig_default: Option<String>,
) -> String {
    nsmem::resolve_namespace(
        args.launch_namespace(),
        cfg.prefer_context_namespace,
        k8s::context_namespace(context).as_deref(),
        nsmem::NamespaceMemory::load(&nsmem::NamespaceMemory::default_path()).get(context),
        cfg.default_namespace.as_deref(),
        kubeconfig_default
            .as_deref()
            .filter(|ns| !ns.is_empty())
            .unwrap_or("default"),
    )
}

/// Accept both initial key presses and terminal key-repeat events (Windows
/// Console API and Kitty keyboard protocol terminals send `Repeat` when a key
/// is held down), while ignoring `Release`.
fn accept_key_event(kind: KeyEventKind) -> bool {
    matches!(kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

/// Drain `first` plus up to `max.saturating_sub(1)` additional queued messages
/// from `rx` so a flood of background events cannot starve input or redraws.
fn drain_msg_batch<T>(first: T, rx: &mut mpsc::Receiver<T>, max: usize) -> Vec<T> {
    let extra = max.saturating_sub(1);
    let mut batch = Vec::with_capacity(1);
    batch.push(first);
    for _ in 0..extra {
        match rx.try_recv() {
            Ok(msg) => batch.push(msg),
            Err(_) => break,
        }
    }
    batch
}

/// Feed keys to the app and redraw, unless more input is already waiting.
/// Drawing after every key let a fast wheel burst queue up faster than it was
/// drawn, and the backlog delayed the next change of direction. `dirty` is
/// left set when the redraw is owed to the frame tick, and cleared when the
/// frame was drawn here. No keys leaves it untouched.
#[allow(clippy::too_many_arguments)]
async fn dispatch(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    keys: Vec<crossterm::event::KeyEvent>,
    reader: &mut Option<crossterm::event::EventStream>,
    captured: bool,
    dirty: &mut bool,
    termination: &mut terminal::Termination,
    teardown: &mut TerminalTeardown,
) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut drawn = false;
    for key in keys {
        let mode = app.mode;
        app.handle_key(key)?;
        take_suspend(terminal, app, reader, captured, termination, teardown).await;
        if app.should_quit || termination.requested() {
            return Ok(());
        }
        // A new popup or view learns its scroll limits when drawn. Draw it
        // now so the next key does not clamp against the old view's limits.
        drawn = app.mode != mode;
        if drawn {
            ui::present(terminal, app)?;
        }
    }
    // Polling with a zero timeout only checks crossterm's buffer and the tty;
    // the queued input stays there for `EventStream` to deliver.
    if !drawn && crossterm::event::poll(Duration::ZERO)? {
        *dirty = true;
        return Ok(());
    }
    if !drawn {
        ui::present(terminal, app)?;
    }
    *dirty = false;
    Ok(())
}

/// Run whatever interactive command the app just queued, if any. Called after
/// every path that can queue one — a keystroke, a mouse click, and a background
/// message (the PVC browser resolves which pod to exec into asynchronously, so
/// its shell is requested from a message, not from the keystroke that asked
/// for it). A command can queue another as it finishes: the decoded Secret
/// editor reopens on a document that does not parse.
async fn take_suspend(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    reader: &mut Option<crossterm::event::EventStream>,
    captured: bool,
    termination: &mut terminal::Termination,
    teardown: &mut TerminalTeardown,
) {
    if app.pending.is_none() {
        return;
    }
    // Drop `EventStream` and synchronize with crossterm's reader lock before
    // releasing the terminal so its background thread cannot steal keystrokes
    // from `$EDITOR`, `kubectl exec`, `kubectl attach`, or the shell on `Ctrl-Z`.
    terminal::stop_event_stream(reader);
    #[cfg(not(unix))]
    let _ = teardown;
    while let Some(command) = app.pending.take() {
        let (argv, recovery) = match command {
            app::Suspend::Shell(argv) => (argv, None),
            app::Suspend::Recovery { argv, failure } => (argv, Some(failure)),
            app::Suspend::Authenticate { context, switch } => {
                terminal::authenticate(terminal, app, context, switch, captured, termination).await;
                if termination.requested() {
                    app.should_quit = true;
                    return;
                }
                terminal_title::set(app.terminal_title().as_deref());
                continue;
            }
            app::Suspend::Stop => {
                // The shell owns the terminal until `fg`, so drop sofka's title.
                terminal_title::clear();
                #[cfg(unix)]
                {
                    app.suspend_port_forwards();
                    match terminal::stop(terminal, captured, termination).await {
                        Ok(terminal::StopOutcome::Resumed) => app.resume_port_forwards(),
                        Ok(terminal::StopOutcome::TerminatedReleased) => {
                            app.stop_all_port_forwards();
                            *teardown = TerminalTeardown::AlreadyReleased;
                            app.should_quit = true;
                            return;
                        }
                        Err(error) => {
                            app.resume_port_forwards();
                            app.stop_failed(&error);
                        }
                    }
                }
                if termination.requested() {
                    app.stop_all_port_forwards();
                    app.should_quit = true;
                    return;
                }
                terminal_title::set(app.terminal_title().as_deref());
                continue;
            }
        };
        let target = app.shell_target.take();
        let result = terminal::suspend_and_run(terminal, &argv, captured, termination).await;
        if termination.requested() {
            app.should_quit = true;
            return;
        }
        app.handle_command_result(target, result, recovery);
        app.after_suspend();
        terminal_title::set(app.terminal_title().as_deref());
    }
    if !app.should_quit && !termination.requested() {
        *reader = Some(crossterm::event::EventStream::new());
    }
}

async fn run(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    rx: &mut mpsc::Receiver<store::Msg>,
) -> Result<TerminalTeardown> {
    let mut termination = terminal::Termination::new()?;
    let mut teardown = TerminalTeardown::Restore;
    let mut reader = Some(crossterm::event::EventStream::new());
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut activity_frame = tokio::time::interval(Duration::from_millis(100));
    activity_frame.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Watch messages mark the frame dirty and the redraw waits for this
    // interval, so a rollout storm costs at most ~60 renders a second instead
    // of one per message. Keys still redraw immediately for input latency,
    // except while more input is waiting (see `dispatch`).
    let mut frame = tokio::time::interval(Duration::from_millis(16));
    frame.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = false;
    // Tracks whether mouse capture is currently on, so it can follow the mode:
    // document views release it for native text selection (see
    // `wants_mouse_capture`) and the session setting.
    let mut captured = app.wants_mouse_capture();
    // Reassembles cursor-key escape sequences split mid-read; only ever fed
    // while capture is released, which is the only time they can arrive.
    let mut repair = altscroll::Repair::default();
    let mut repair_deadline: Option<tokio::time::Instant> = None;

    let mut title = terminal_title::Title::default();
    ui::present(terminal, app)?;
    loop {
        if app.should_quit || termination.requested() {
            return Ok(teardown);
        }

        title.update(app.terminal_title());

        if app.wants_mouse_capture() != captured {
            captured = !captured;
            if captured {
                let _ =
                    crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
            } else {
                let _ =
                    crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
            }
            // No more alternate-scroll sequences either way: release any Esc
            // still waiting for a tail that can no longer come.
            repair_deadline = None;
            dispatch(
                terminal,
                app,
                repair.flush(),
                &mut reader,
                captured,
                &mut dirty,
                &mut termination,
                &mut teardown,
            )
            .await?;
            if app.should_quit || termination.requested() {
                return Ok(teardown);
            }
        }

        if reader.is_none() {
            reader = Some(crossterm::event::EventStream::new());
        }

        tokio::select! {
            _ = termination.wait() => {
                app.should_quit = true;
                return Ok(teardown);
            }
            maybe_event = async { reader.as_mut().expect("event stream").next().await } => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) if accept_key_event(key.kind) => {
                        // With capture released the wheel reaches us as
                        // cursor-key escape sequences, and a fast burst can
                        // split one across reads; `altscroll` puts those back
                        // together. Nothing to repair while capture is on, so
                        // the key goes straight through.
                        let was_pending = repair.pending();
                        let keys = if captured {
                            vec![key]
                        } else {
                            repair.push(key)
                        };
                        if !repair.pending() {
                            repair_deadline = None;
                        } else if !was_pending || !keys.is_empty() {
                            repair_deadline =
                                Some(tokio::time::Instant::now() + altscroll::Repair::TIMEOUT);
                        }
                        dispatch(
                            terminal,
                            app,
                            keys,
                            &mut reader,
                            captured,
                            &mut dirty,
                            &mut termination,
                            &mut teardown,
                        )
                        .await?;
                    }
                    Some(Ok(Event::Mouse(m))) if captured => {
                        app.handle_mouse(m)?;
                        take_suspend(
                            terminal,
                            app,
                            &mut reader,
                            captured,
                            &mut termination,
                            &mut teardown,
                        )
                        .await;
                        dirty = true;
                    }
                    Some(Err(_)) | None => return Ok(teardown),
                    Some(Ok(Event::Resize(_, _))) => {
                        ui::present(terminal, app)?;
                        dirty = false;
                    }
                    _ => dirty = true,
                }
            }
            Some(msg) = rx.recv() => {
                // Batch queued updates up to `MAX_MSG_BATCH` so a watch storm
                // cannot starve keyboard input or frame ticks.
                app.handle_msgs(drain_msg_batch(msg, rx, MAX_MSG_BATCH));
                if let Some(seq) = app.take_osc52() {
                    emit_osc52(&seq);
                }
                if let Some(text) = app.take_notification() {
                    app.run_notify_command(&text);
                    ring_notification(&text, &app.notify_cfg);
                }
                take_suspend(
                    terminal,
                    app,
                    &mut reader,
                    captured,
                    &mut termination,
                    &mut teardown,
                )
                .await;
                dirty = true;
            }
            _ = activity_frame.tick(), if app.plugin_activity_visible() => {
                dirty = true;
            }
            _ = frame.tick(), if dirty || app.scrollbar_activity.is_some() => {
                let expired = app.expire_scrollbars();
                if dirty || expired {
                    ui::present(terminal, app)?;
                    dirty = false;
                }
            }
            _ = tick.tick() => {
                app.reap_port_forwards(); // age columns + drop dead forwards
                app.expire_flash();
                app.check_journal_error();
                app.detect_resume();
                app.renew_credentials();
                app.follow_argocd_operation();
                dirty = true;
            }
            // A held Esc was a real keypress after all, not the head of a
            // split escape sequence: act on it once its fixed deadline expires,
            // even under continuous watch traffic.
            _ = async {
                if let Some(deadline) = repair_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if repair_deadline.is_some() => {
                repair_deadline = None;
                dispatch(
                    terminal,
                    app,
                    repair.flush(),
                    &mut reader,
                    captured,
                    &mut dirty,
                    &mut termination,
                    &mut teardown,
                )
                .await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn experimental_describe_is_opt_in() {
        assert!(
            !Args::try_parse_from(["sofka"])
                .unwrap()
                .experimental_describe
        );
        for argv in [
            vec!["sofka", "--experimental-describe", "pods"],
            vec!["sofka", "pods", "--experimental-describe"],
        ] {
            assert!(Args::try_parse_from(argv).unwrap().experimental_describe);
        }
    }

    #[test]
    fn missing_kubeconfig_file_is_an_error() {
        let dir =
            std::env::temp_dir().join(format!("sofka-missing-kubeconfig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("kubeconfig");
        let args =
            Args::try_parse_from(["sofka", "--kubeconfig", missing.to_str().unwrap()]).unwrap();
        let error = args.validate_kubeconfig().unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("kubeconfig file not found: {}", missing.display())
        );

        std::fs::create_dir_all(&missing).unwrap();
        let args =
            Args::try_parse_from(["sofka", "--kubeconfig", missing.to_str().unwrap()]).unwrap();
        let error = args.validate_kubeconfig().unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("kubeconfig is not a file: {}", missing.display())
        );
        std::fs::remove_dir(&missing).unwrap();

        std::fs::write(&missing, "apiVersion: v1\n").unwrap();
        let args =
            Args::try_parse_from(["sofka", "--kubeconfig", missing.to_str().unwrap()]).unwrap();
        assert!(args.validate_kubeconfig().is_ok());
        assert!(
            Args::try_parse_from(["sofka"])
                .unwrap()
                .validate_kubeconfig()
                .is_ok()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn context_picker_launch_validates_explicit_context() {
        for alias in ["ctx", "contexts"] {
            let args = Args::try_parse_from(["sofka", alias, "--context", "prod"]).unwrap();
            assert!(args.validate_picker_context(&["prod".into()]).is_ok());
            for contexts in [vec![], vec!["other".into()]] {
                let error = args.validate_picker_context(&contexts).unwrap_err();
                assert!(error.to_string().contains("context 'prod' not found"));
            }
            let args = Args::try_parse_from(["sofka", alias]).unwrap();
            assert!(args.validate_picker_context(&["other".into()]).is_ok());
        }
    }

    #[test]
    fn context_picker_launch_namespace_flags() {
        for alias in ["ctx", "contexts"] {
            for (flags, expected) in [
                (vec![], None),
                (vec!["--namespace", "payments"], Some("payments")),
                (vec!["--all-namespaces"], Some("")),
                (vec!["-n", "payments", "-A"], Some("")),
            ] {
                let args = Args::try_parse_from(["sofka", alias].into_iter().chain(flags)).unwrap();
                assert_eq!(args.launch_namespace().as_deref(), expected);
            }
        }
    }

    #[test]
    fn context_picker_launch_aliases_and_context_flag() {
        for alias in ["ctx", "contexts"] {
            let args = Args::try_parse_from(["sofka", alias, "--context", "prod"]).unwrap();
            assert!(args.context_picker().unwrap());
            assert_eq!(args.context.as_deref(), Some("prod"));
            for flag in ["--check", "--snapshot"] {
                let args = Args::try_parse_from(["sofka", alias, flag]).unwrap();
                assert!(args.context_picker().is_err());
            }
        }
        for argv in [
            vec!["sofka"],
            vec!["sofka", "dp"],
            vec!["sofka", "--context", "prod"],
        ] {
            assert!(
                !Args::try_parse_from(argv)
                    .unwrap()
                    .context_picker()
                    .unwrap()
            );
        }
    }

    #[test]
    fn completion_resource_can_be_selected_explicitly() {
        let args = Args::try_parse_from(["sofka", "--resource", "completion"]).unwrap();
        assert!(args.command.is_none());
        assert_eq!(args.resource(), Some("completion"));
    }

    #[test]
    fn plugin_cli_and_explicit_plugin_resource_do_not_conflict() {
        let args = Args::try_parse_from(["sofka", "plugin", "update", "resource-summary"]).unwrap();
        assert!(matches!(
            args.command,
            Some(Command::Plugin(sofka::plugin_cli::PluginArgs {
                command: sofka::plugin_cli::PluginCommand::Update { ref plugins, .. }, ..
            })) if plugins == &["resource-summary"]
        ));

        let args = Args::try_parse_from(["sofka", "--resource", "plugin"]).unwrap();
        assert!(args.command.is_none());
        assert_eq!(args.resource(), Some("plugin"));
    }

    #[test]
    fn check_update_prints_the_upgrade_for_a_newer_release() {
        let args = Args::try_parse_from(["sofka", "check-update"]).unwrap();
        assert!(matches!(args.command, Some(Command::CheckUpdate)));

        let newer = sofka::update::Release {
            version: "999.0.0".into(),
            url: "https://github.com/nklmilojevic/sofka/releases/tag/v999.0.0".into(),
        };
        assert_eq!(
            check_update_lines(&newer, sofka::update::InstallMethod::Homebrew),
            [
                format!(
                    "sofka v999.0.0 is available (running v{})",
                    diagnostics::VERSION
                ),
                "  notes:   https://github.com/nklmilojevic/sofka/releases/tag/v999.0.0".into(),
                "  upgrade: brew upgrade sofka".into(),
            ]
        );
        let current = sofka::update::Release {
            version: diagnostics::VERSION.into(),
            url: String::new(),
        };
        assert_eq!(
            check_update_lines(&current, sofka::update::InstallMethod::Homebrew),
            [format!(
                "sofka v{0} is up to date (latest release: v{0})",
                diagnostics::VERSION
            )]
        );
    }

    #[test]
    fn launch_opens_the_requested_resource_before_the_configured_default() {
        let launch = |argv: [&str; 3]| {
            Args::try_parse_from(argv.into_iter().filter(|a| !a.is_empty()))
                .unwrap()
                .launch_resource(Some("svc"))
        };
        assert_eq!(launch(["sofka", "--resource", "plugin"]), "plugin");
        assert_eq!(launch(["sofka", "deploy", ""]), "deploy");
        assert_eq!(launch(["sofka", "", ""]), "svc");
        assert_eq!(
            Args::try_parse_from(["sofka"])
                .unwrap()
                .launch_resource(None),
            "pods"
        );
    }

    #[test]
    fn tls_resumption_is_disabled_only_when_requested() {
        assert!(!Args::try_parse_from(["sofka"]).unwrap().no_tls_resumption);
        for mode in ["--check", "--snapshot", "pods"] {
            let args = Args::try_parse_from(["sofka", mode, "--no-tls-resumption"]).unwrap();
            assert!(args.no_tls_resumption);
            assert!(!args.allow_v1_client_cert);
        }
        let args = Args::try_parse_from([
            "sofka",
            "--no-tls-resumption",
            "--plugin-adapter",
            "sanitize",
        ])
        .unwrap();
        assert!(args.no_tls_resumption);
    }

    #[test]
    fn v1_client_cert_requires_an_explicit_cli_flag() {
        assert!(
            !Args::try_parse_from(["sofka"])
                .unwrap()
                .allow_v1_client_cert
        );
        for mode in ["--check", "--snapshot"] {
            let args = Args::try_parse_from(["sofka", mode, "--allow-v1-client-cert"]).unwrap();
            assert!(args.allow_v1_client_cert);
        }
        let args = Args::try_parse_from([
            "sofka",
            "--plugin-adapter",
            "sanitize",
            "--allow-v1-client-cert",
        ])
        .unwrap();
        assert!(args.allow_v1_client_cert);
    }

    #[test]
    fn check_update_lines_sanitize_control_and_escape_sequences() {
        let malicious = sofka::update::Release {
            version: "999.0.0\x1b[31m\r\u{202e}".into(),
            url: "https://user:secret@example.com/release\x1b]0;pwn\x07".into(),
        };
        let lines = check_update_lines(&malicious, sofka::update::InstallMethod::Homebrew);
        let joined = lines.join("\n");
        assert!(!joined.contains('\x1b'), "{joined:?}");
        assert!(!joined.contains('\r'), "{joined:?}");
        assert!(!joined.contains('\x07'), "{joined:?}");
        assert!(!joined.contains('\u{202e}'), "{joined:?}");
        assert!(!joined.contains("secret"), "{joined:?}");
    }

    #[tokio::test]
    async fn check_summary_lines_sanitize_and_redact_cluster_fields() {
        let mut cluster = Cluster::disconnected(Some("prod\x1b[2J"));
        cluster.cluster_name = "eu\r\u{202e}prod".into();
        cluster.cluster_url = "https://admin:hunter2@api.example.com:6443/\x1b[31m".into();
        cluster.server_version = "v1.31.0\x1b]52;c;YQ==\x07".into();
        cluster.default_namespace = "default\x07".into();
        let probe = k8s::WatchProbe::Ran {
            synced: None,
            objects: 0,
            polling: false,
            errors: 1,
            last_error: Some("Bearer supersecret\x1b[31m".into()),
        };
        let namespaces: std::result::Result<usize, &str> = Err("denied\x1b[2J Bearer othersecret");
        let lines = check_summary_lines(&cluster, &namespaces, "pods\x1b[0m", "ns\r", &probe);
        let joined = lines.join("\n");
        assert!(!joined.contains('\x1b'), "{joined:?}");
        assert!(!joined.contains('\r'), "{joined:?}");
        assert!(!joined.contains('\x07'), "{joined:?}");
        assert!(!joined.contains('\u{202e}'), "{joined:?}");
        assert!(!joined.contains("hunter2"), "{joined:?}");
        assert!(!joined.contains("supersecret"), "{joined:?}");
        assert!(!joined.contains("othersecret"), "{joined:?}");
    }

    #[test]
    fn accept_key_event_handles_press_and_repeat_only() {
        assert!(accept_key_event(KeyEventKind::Press));
        assert!(accept_key_event(KeyEventKind::Repeat));
        assert!(!accept_key_event(KeyEventKind::Release));
    }

    #[tokio::test]
    async fn drain_msg_batch_caps_per_turn_and_preserves_remainder() {
        let (tx, mut rx) = mpsc::channel(512);
        for i in 0..300usize {
            tx.send(i).await.unwrap();
        }
        let first = rx.recv().await.unwrap();
        let batch = drain_msg_batch(first, &mut rx, MAX_MSG_BATCH);
        assert_eq!(batch.len(), MAX_MSG_BATCH);
        assert_eq!(batch.first().copied(), Some(0));
        assert_eq!(batch.last().copied(), Some(MAX_MSG_BATCH - 1));

        let next = rx.recv().await.unwrap();
        let rest = drain_msg_batch(next, &mut rx, MAX_MSG_BATCH);
        assert_eq!(rest.len(), 300 - MAX_MSG_BATCH);
        assert_eq!(rest.first().copied(), Some(MAX_MSG_BATCH));
        assert_eq!(rest.last().copied(), Some(299));
    }

    #[test]
    fn panic_hook_guard_restores_previous_hook_on_drop() {
        const CHILD_ENV: &str = "SOFKA_PANIC_HOOK_GUARD_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};

            let orig_calls = Arc::new(AtomicUsize::new(0));
            let orig_seen = Arc::clone(&orig_calls);
            std::panic::set_hook(Box::new(move |_| {
                orig_seen.fetch_add(1, Ordering::SeqCst);
            }));

            let guard = PanicHookGuard::save_current();
            let (tx, _rx) = mpsc::channel(4);
            install_panic_hook(tx);
            drop(guard);

            let _ = std::panic::catch_unwind(|| panic!("after guard drop"));
            assert_eq!(orig_calls.load(Ordering::SeqCst), 1);
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::panic_hook_guard_restores_previous_hook_on_drop",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_ctrl_z_bg_sigterm_skips_terminal_restore_writes() {
        use std::fs::File;
        use std::io::{self, Read, Write};
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::Instant;

        const ROLE_ENV: &str = "SOFKA_MAIN_BG_TERM_ROLE";
        const TEST_NAME: &str = "tests::run_ctrl_z_bg_sigterm_skips_terminal_restore_writes";

        fn cooked() -> bool {
            // SAFETY: tcgetattr writes the settings of stdin.
            let mut settings: libc::termios = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::tcgetattr(0, &mut settings) }, 0);
            settings.c_lflag & (libc::ICANON | libc::ECHO) == (libc::ICANON | libc::ECHO)
        }

        match std::env::var(ROLE_ENV).as_deref() {
            Ok("child") => {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let (tx, mut rx) = mpsc::channel(32);
                    let mut app = App::new(Cluster::disconnected(None), tx);
                    let cfg: config::Config = toml::from_str(
                        "[keys.global]\nsuspend = 'ctrl-z'\n[keys.table]\nfaults = 'Z'\n[keys.logs]\nlog_warnings = 'Z'\n[keys.events]\nfaults = 'Z'",
                    )
                    .unwrap();
                    app.keymap = keymap::Keymap::compile(&cfg.keys).unwrap();
                    app.mouse_enabled = true;
                    app.terminal_title = true;
                    let mut terminal = ratatui::try_init().unwrap();
                    crossterm::execute!(
                        io::stdout(),
                        crossterm::event::EnableMouseCapture
                    )
                    .unwrap();
                    let teardown = run(&mut terminal, &mut app, &mut rx).await.unwrap();
                    assert_eq!(teardown, TerminalTeardown::AlreadyReleased);
                    restore_terminal(terminal, teardown);
                    assert!(cooked(), "restore_terminal mutated cooked background tty");
                });
                return;
            }
            Ok("shell") => {
                // SAFETY: Ignoring SIGTTOU lets this test shell manage foreground pgrp.
                unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                cmd.args(["--exact", TEST_NAME, "--nocapture"])
                    .env(ROLE_ENV, "child");
                // SAFETY: Only async-signal-safe calls before exec.
                unsafe {
                    cmd.pre_exec(|| {
                        libc::signal(libc::SIGTTOU, libc::SIG_DFL);
                        if libc::setpgid(0, 0) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                let job = cmd.spawn().unwrap().id() as libc::pid_t;
                // SAFETY: Plain integers for this isolated session.
                unsafe {
                    libc::setpgid(job, job);
                    assert_eq!(libc::tcsetpgrp(0, job), 0);
                }
                let mut status = 0;
                // SAFETY: Reap stop status of our child.
                assert_eq!(
                    unsafe { libc::waitpid(job, &mut status, libc::WUNTRACED) },
                    job
                );
                assert!(libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGTSTP);
                // SAFETY: Take back terminal and resume child in background.
                unsafe {
                    assert_eq!(libc::tcsetpgrp(0, libc::getpgrp()), 0);
                    assert_eq!(libc::kill(-job, libc::SIGCONT), 0);
                }
                assert!(cooked(), "stopped TUI left terminal in raw mode");
                println!("JOB_STOPPED");
                io::stdout().flush().unwrap();
                std::thread::sleep(Duration::from_millis(100));
                // SAFETY: Terminate the backgrounded TUI.
                unsafe {
                    assert_eq!(libc::kill(job, libc::SIGTERM), 0);
                }
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let rc = unsafe { libc::waitpid(job, &mut status, libc::WNOHANG) };
                    if rc == job {
                        assert!(
                            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                            "backgrounded run() did not exit cleanly: {status}"
                        );
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "backgrounded run() hung after SIGTERM"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert!(cooked(), "backgrounded teardown altered terminal mode");
                println!("BG_TERM_DONE");
                io::stdout().flush().unwrap();
                return;
            }
            _ => {}
        }

        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: Output pointers and winsize are valid.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size,
                )
            },
            0
        );
        // SAFETY: Each descriptor receives one owner.
        let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        // SAFETY: F_SETFD accepts FD_CLOEXEC for these valid descriptors.
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_ne!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                -1
            );
        }
        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    // SAFETY: Terminates only this test's isolated session leader.
                    unsafe {
                        libc::kill(-(self.0.id() as libc::pid_t), libc::SIGKILL);
                    }
                    let _ = self.0.wait();
                }
            }
        }
        let mut child = ChildGuard({
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", TEST_NAME, "--nocapture"])
                .env(ROLE_ENV, "shell")
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave));
            // SAFETY: Only async-signal-safe calls before exec.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            cmd.spawn().unwrap()
        });
        let mut out = Vec::new();
        let read_until = |master: &mut File, out: &mut Vec<u8>, needle: &[u8]| -> Vec<u8> {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Some(pos) = out.windows(needle.len()).position(|w| w == needle) {
                    let end = pos + needle.len();
                    let prefix = out[..pos].to_vec();
                    out.drain(..end);
                    return prefix;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {:?}; got {:?}",
                    String::from_utf8_lossy(needle),
                    String::from_utf8_lossy(out)
                );
                let mut pfd = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: Valid pollfd.
                if unsafe { libc::poll(&mut pfd, 1, 50) } > 0 {
                    let mut buf = [0u8; 4096];
                    match master.read(&mut buf) {
                        Ok(0) => panic!(
                            "PTY closed before {:?}; got {:?}",
                            String::from_utf8_lossy(needle),
                            String::from_utf8_lossy(out)
                        ),
                        Ok(n) => out.extend_from_slice(&buf[..n]),
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => panic!(
                            "PTY read failed ({err}) before {:?}; got {:?}",
                            String::from_utf8_lossy(needle),
                            String::from_utf8_lossy(out)
                        ),
                    }
                }
            }
        };

        read_until(&mut master, &mut out, b"\x1b[?2026l");
        master.write_all(b"\x1a").unwrap();
        read_until(&mut master, &mut out, b"JOB_STOPPED");
        let after_stop = read_until(&mut master, &mut out, b"BG_TERM_DONE");
        assert!(
            !after_stop.contains(&0x1b),
            "backgrounded teardown wrote escape bytes: {:?}",
            String::from_utf8_lossy(&after_stop)
        );
        // Drain remaining PTY output while waiting so macOS PTY close cannot
        // deadlock on unread test-harness trailer output.
        let finish_deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < finish_deadline,
                "shell helper did not exit in time"
            );
            let mut pfd = libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: Valid pollfd.
            if unsafe { libc::poll(&mut pfd, 1, 10) } > 0 && pfd.revents & libc::POLLIN != 0 {
                let _ = master.read(&mut [0u8; 4096]);
            }
        };
        assert!(status.success(), "shell helper failed: {status}");
    }
}
