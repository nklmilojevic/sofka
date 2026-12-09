use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result};
use clap::{CommandFactory as _, Parser};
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

    /// Initial table filter expression (same syntax as `/`).
    #[arg(
        long,
        value_name = "EXPR",
        allow_hyphen_values = true,
        value_parser = parse_cli_filter,
        conflicts_with = "check"
    )]
    filter: Option<String>,

    /// Configured bookmark to open on launch.
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["resource", "explicit_resource", "check"]
    )]
    bookmark: Option<String>,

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
    let proxy_warnings = sofka::k8s::check_no_proxy_env();
    if completion::try_complete() {
        return Ok(());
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct StartupPlan {
    connect_context: Option<String>,
    context_picker: bool,
    target: app::LaunchTarget,
}

fn is_cli_option_token(token: &str) -> bool {
    if !token.starts_with('-') || token.chars().any(char::is_whitespace) {
        return false;
    }
    if matches!(token, "--" | "-h" | "--help" | "-V" | "--version") {
        return true;
    }
    let cmd = Args::command();
    if let Some(long) = token.strip_prefix("--") {
        let name = long.split_once('=').map_or(long, |(name, _)| name);
        return cmd.get_arguments().any(|arg| arg.get_long() == Some(name));
    }
    token
        .strip_prefix('-')
        .and_then(|short| short.chars().next())
        .is_some_and(|ch| cmd.get_arguments().any(|arg| arg.get_short() == Some(ch)))
}

fn parse_cli_filter(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if is_cli_option_token(trimmed) {
        return Err(format!(
            "missing --filter expression before CLI option '{trimmed}' (quote it as '\"{trimmed}\"' to match literally)"
        ));
    }
    Ok(raw.to_string())
}

fn normalize_filter(expr: &str) -> Option<String> {
    let trimmed = expr.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn resolve_startup_plan(
    args: &Args,
    loader: &config::ConfigLoader,
    kubeconfig_target: Option<(&str, &str)>,
) -> Result<StartupPlan> {
    if let Some(expr) = &args.filter
        && let Some(error) = sofka::filter::parse(expr).error()
    {
        anyhow::bail!("invalid --filter: {error}");
    }
    let cli_filter = args.filter.as_deref().and_then(normalize_filter);

    if let Some(name) = &args.bookmark {
        let (ctx, cluster) = match kubeconfig_target {
            Some((ctx, cluster)) => (ctx, cluster),
            None => (args.context.as_deref().unwrap_or(""), ""),
        };
        let cfg = loader.resolve_read_only(ctx, cluster).config;
        let mut bm = cfg
            .bookmarks
            .into_iter()
            .find(|b| b.name == *name)
            .ok_or_else(|| anyhow::anyhow!("bookmark '{name}' not found"))?;
        if bm.resource.trim().is_empty() {
            anyhow::bail!("bookmark '{name}' has no resource");
        }
        let connect_context = args.context.clone().or_else(|| bm.context.clone());
        bm.context = None;
        if let Some(ns) = args.launch_namespace() {
            bm.namespace = Some(ns);
        }
        if args.filter.is_some() {
            bm.filter = cli_filter;
        }
        if let Some(expr) = bm.filter.as_deref()
            && let Some(error) = sofka::filter::parse(expr).error()
        {
            anyhow::bail!("bookmark '{name}' has invalid filter: {error}");
        }
        return Ok(StartupPlan {
            connect_context,
            context_picker: false,
            target: app::LaunchTarget::Bookmark(Box::new(bm)),
        });
    }

    let context_picker = args.context_picker()?;
    let resource = if context_picker {
        None
    } else {
        args.resource().map(str::to_string)
    };
    if let Some(expr) = cli_filter.as_deref()
        && resource.as_deref().is_some_and(app::is_api_resources_alias)
    {
        let parsed = sofka::filter::parse(expr);
        if parsed.labels().is_some() || parsed.fields().is_some() {
            anyhow::bail!("{}", app::API_RESOURCES_SELECTOR_WARNING);
        }
    }
    Ok(StartupPlan {
        connect_context: args.context.clone(),
        context_picker,
        target: app::LaunchTarget::Resource {
            resource,
            namespace: args.launch_namespace(),
            filter: cli_filter,
        },
    })
}

async fn run_main(args: Args, proxy_warnings: Vec<String>) -> Result<()> {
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

    let base = loader.resolve_read_only("", "").config;
    start_logging(&base.logging, &mut config_warnings);
    for w in proxy_warnings {
        eprintln!("warning: {}", diagnostics::printable(&w));
        sofka::log_warn!("proxy.no_proxy", warning = w);
        config_warnings.push(w);
    }

    if let Some(info) = info_request(&args) {
        let result = run_info(&info, &args, &loader, &mut config_warnings).await;
        applog::shutdown();
        return result;
    }

    if let Err(error) = args.validate_kubeconfig() {
        applog::shutdown();
        return Err(error);
    }
    let kubeconfig_target = args.bookmark.as_ref().and_then(|_| {
        k8s::context_info(args.context.as_deref()).map(|(ctx, cluster, _)| (ctx, cluster))
    });
    let plan = match resolve_startup_plan(
        &args,
        &loader,
        kubeconfig_target
            .as_ref()
            .map(|(ctx, cluster)| (ctx.as_str(), cluster.as_str())),
    ) {
        Ok(plan) => plan,
        Err(error) => {
            applog::shutdown();
            return Err(error);
        }
    };
    let mut context_picker = plan.context_picker;
    let connect_context = plan.connect_context.as_deref();

    let (mut cluster, connect_error) = if context_picker {
        if args.context.is_some() {
            args.validate_picker_context(&Cluster::list_contexts().map_err(anyhow::Error::msg)?)?;
        }
        (Cluster::disconnected(connect_context), None)
    } else {
        eprintln!("Connecting to cluster…");
        let connect = || async {
            match connect_context {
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
        if let Err(e) = &connected
            && k8s::exec_needs_input(e.as_ref()).is_some()
            && std::io::IsTerminal::is_terminal(&std::io::stdin())
        {
            eprintln!("The exec auth plugin needs input; running it on this terminal…");
            match k8s::authenticate_interactively(connect_context).await {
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
                    Cluster::disconnected(connect_context),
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
    let fleet_marks_path = fleet::FleetMarks::default_path();
    app.fleet_marks = fleet::FleetMarks::load(&fleet_marks_path);
    app.fleet_marks_path = Some(fleet_marks_path);
    let sort_memory_path = sortmem::SortMemory::default_path();
    app.sort_memory = sortmem::SortMemory::load(&sort_memory_path);
    app.sort_memory_path = Some(sort_memory_path);
    app.load_cached_release(&sofka::update::cache_path());
    let namespace_memory_path = nsmem::NamespaceMemory::default_path();
    app.namespace_memory = nsmem::NamespaceMemory::load(&namespace_memory_path);
    if !args.snapshot {
        app.namespace_memory_path = Some(namespace_memory_path);
    }
    match Cluster::list_contexts() {
        Ok(contexts) => app.all_contexts = contexts,
        Err(e) => {
            eprintln!("warning: {}", diagnostics::printable(&e));
            config_warnings.push(e);
        }
    }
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
    for w in &applied.warnings {
        eprintln!("warning: {}", diagnostics::printable(w));
    }
    config_warnings.extend(applied.warnings);
    app.config_warnings = config_warnings;

    let launch_namespace = match &plan.target {
        app::LaunchTarget::Resource { namespace, .. } => namespace.clone(),
        app::LaunchTarget::Bookmark(_) => None,
    };
    app.namespace = nsmem::resolve_namespace(
        launch_namespace,
        prefer_context_namespace,
        app.cluster.context_namespace.as_deref(),
        app.namespace_memory.get(&app.cluster.context),
        default_namespace.as_deref(),
        &app.cluster.default_namespace,
    );
    match &connect_error {
        Some(err) => app.start_disconnected(err, plan.target),
        None if context_picker => app.start_context_picker(plan.target),
        None => {
            app.start_launch(plan.target, default_resource.as_deref());
            app.start_autostart_forwards();
        }
    }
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
    drop(panic_guard);
    app.stop_all_port_forwards();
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
    Restore,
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

// Route background-task panics into the TUI instead of through ratatui's
// restore. Tokio catches a panic in a spawned task and the process survives —
// but ratatui's hook has already torn the terminal down by then, leaving a
// live TUI drawing into the primary screen with raw mode off and no usable
// input. Report those as an in-app error flash and keep the terminal alone.
// A main-thread panic is fatal, so there the ratatui hook (restore + default
// report) is right; we only add the cursor it forgets.
//
// Must be installed after `ratatui::try_init()` so the previous hook is ratatui's.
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

async fn snapshot(app: &mut App, rx: &mut mpsc::Receiver<store::Msg>) -> Result<()> {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Some(msg)) => app.handle_msg(msg),
            Ok(None) => break,
            Err(_) => {}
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

fn emit_osc52(seq: &str) {
    let _ = crossterm::execute!(std::io::stdout(), crossterm::style::Print(seq));
}

fn ring_notification(text: &str, cfg: &config::NotifyConfig) {
    let seq = app::notification_sequence(text, cfg);
    if !seq.is_empty() {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::style::Print(seq));
    }
}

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

fn accept_key_event(kind: KeyEventKind) -> bool {
    matches!(kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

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

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    keys: Vec<crossterm::event::KeyEvent>,
    reader: &mut terminal::EventReader,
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

async fn take_suspend(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    reader: &mut terminal::EventReader,
    captured: bool,
    termination: &mut terminal::Termination,
    teardown: &mut TerminalTeardown,
) {
    if app.pending.is_none() {
        return;
    }
    reader.stop();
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
}

async fn run(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    rx: &mut mpsc::Receiver<store::Msg>,
) -> Result<TerminalTeardown> {
    let mut termination = terminal::Termination::new()?;
    let mut teardown = TerminalTeardown::Restore;
    let mut reader = terminal::EventReader::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut activity_frame = tokio::time::interval(Duration::from_millis(100));
    activity_frame.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut frame = tokio::time::interval(Duration::from_millis(16));
    frame.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = false;
    let mut captured = app.wants_mouse_capture();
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

        tokio::select! {
            _ = termination.wait() => {
                app.should_quit = true;
                return Ok(teardown);
            }
            maybe_event = reader.next() => {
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
                app.reap_port_forwards();
                app.expire_flash();
                app.check_journal_error();
                app.detect_resume();
                app.renew_credentials();
                app.follow_argocd_operation();
                dirty = true;
            }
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
                // SAFETY: fd 0 is the PTY slave and this process is a session leader after setsid.
                unsafe {
                    assert_ne!(libc::ioctl(0, libc::TIOCSCTTY as _, 0), -1);
                }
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
                // SAFETY: `job` is our direct child PID; setting its pgrp and foregrounding it on fd 0 is valid.
                unsafe {
                    libc::setpgid(job, job);
                    assert_eq!(libc::tcsetpgrp(0, job), 0);
                }
                let mut status = 0;
                assert_eq!(
                    // SAFETY: `job` is our child PID and `status` is a valid out-pointer.
                    unsafe { libc::waitpid(job, &mut status, libc::WUNTRACED) },
                    job
                );
                assert!(libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGTSTP);
                // SAFETY: Restores our shell pgrp as foreground on fd 0 and resumes our child pgrp `job`.
                unsafe {
                    assert_eq!(libc::tcsetpgrp(0, libc::getpgrp()), 0);
                    assert_eq!(libc::kill(-job, libc::SIGCONT), 0);
                }
                assert!(cooked(), "stopped TUI left terminal in raw mode");
                println!("JOB_STOPPED");
                io::stdout().flush().unwrap();
                std::thread::sleep(Duration::from_millis(100));
                // SAFETY: `job` is our unreaped child PID.
                unsafe {
                    assert_eq!(libc::kill(job, libc::SIGTERM), 0);
                }
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    // SAFETY: `job` is our child PID and `status` is a valid out-pointer.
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
        assert_eq!(
            // SAFETY: `master`, `slave`, and `size` are valid pointers; null name/termp select defaults.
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
        // SAFETY: `openpty` returned two freshly allocated, uniquely owned file descriptors.
        let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_ne!(
                // SAFETY: `fd` is an open PTY descriptor owned by this test.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                -1
            );
        }
        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    // SAFETY: Child is an unreaped session/process-group leader spawned with `setsid`.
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
            // SAFETY: `setsid` is async-signal-safe between fork and exec.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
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
                // SAFETY: `pfd` points to one valid `pollfd` for the open `master` descriptor.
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
            // SAFETY: `pfd` points to one valid `pollfd` for the open `master` descriptor.
            if unsafe { libc::poll(&mut pfd, 1, 10) } > 0 && pfd.revents & libc::POLLIN != 0 {
                let _ = master.read(&mut [0u8; 4096]);
            }
        };
        assert!(status.success(), "shell helper failed: {status}");
    }

    fn temp_config_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sofka-cli-launch-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cli_filter_and_bookmark_flags_parse_including_hyphen_values() {
        for (argv, expected_filter, expected_bookmark) in [
            (
                vec!["sofka", "pods", "--filter", "!running"],
                Some("!running"),
                None,
            ),
            (
                vec![
                    "sofka",
                    "pods",
                    "-A",
                    "--filter",
                    "-l app=api status!=Running",
                ],
                Some("-l app=api status!=Running"),
                None,
            ),
            (
                vec!["sofka", "pods", "--filter", "-f spec.nodeName=node-1"],
                Some("-f spec.nodeName=node-1"),
                None,
            ),
            (
                vec!["sofka", "--bookmark", "prod-api"],
                None,
                Some("prod-api"),
            ),
            (
                vec![
                    "sofka",
                    "--bookmark",
                    "prod-api",
                    "--context",
                    "staging",
                    "-A",
                    "--filter",
                    "!running",
                ],
                Some("!running"),
                Some("prod-api"),
            ),
            (
                vec!["sofka", "--bookmark", "prod-api", "--filter", ""],
                Some(""),
                Some("prod-api"),
            ),
        ] {
            let args = Args::try_parse_from(argv.clone()).unwrap();
            assert_eq!(args.filter.as_deref(), expected_filter, "{argv:?}");
            assert_eq!(args.bookmark.as_deref(), expected_bookmark, "{argv:?}");
        }
    }

    #[test]
    fn cli_filter_and_bookmark_conflicts_are_rejected() {
        for argv in [
            vec!["sofka", "--filter", "!running", "--check"],
            vec!["sofka", "--bookmark", "prod-api", "--check"],
            vec!["sofka", "pods", "--bookmark", "prod-api"],
            vec!["sofka", "--resource", "pods", "--bookmark", "prod-api"],
        ] {
            assert!(
                Args::try_parse_from(argv.clone()).is_err(),
                "expected conflict for {argv:?}"
            );
        }
    }

    #[test]
    fn resolve_startup_plan_rejects_invalid_filter_and_bad_bookmarks_before_connect() {
        let dir = temp_config_dir("errors");
        std::fs::write(
            dir.join("config.toml"),
            r#"
[[bookmarks]]
name = "empty-resource"
resource = "   "

[[bookmarks]]
name = "bad-filter"
resource = "pods"
filter = "-l app=api || worker"
"#,
        )
        .unwrap();
        let loader = config::ConfigLoader::from_dir(Some(dir.clone()));

        let args =
            Args::try_parse_from(["sofka", "pods", "--filter", "-l app=api || worker"]).unwrap();
        let err = resolve_startup_plan(&args, &loader, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid --filter"), "{err}");

        let args = Args::try_parse_from(["sofka", "--bookmark", "missing"]).unwrap();
        let err = resolve_startup_plan(&args, &loader, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("bookmark 'missing' not found"), "{err}");

        let args = Args::try_parse_from(["sofka", "--bookmark", "empty-resource"]).unwrap();
        let err = resolve_startup_plan(&args, &loader, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("has no resource"), "{err}");

        let args = Args::try_parse_from(["sofka", "--bookmark", "bad-filter"]).unwrap();
        let err = resolve_startup_plan(&args, &loader, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("has invalid filter"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_startup_plan_handles_bookmark_context_overrides_and_picker_filter() {
        let dir = temp_config_dir("bookmarks");
        let staging_ctx_dir = dir.join("clusters").join("staging-cluster").join("staging");
        std::fs::create_dir_all(&staging_ctx_dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            r#"
[[bookmarks]]
name = "prod-api"
resource = "pods"
context = "prod-eu"
namespace = "checkout"
filter = "status!=Running -l app=api"
sort = "RESTARTS:desc"
view = "xray"
layout = "images"
"#,
        )
        .unwrap();
        std::fs::write(
            staging_ctx_dir.join("config.toml"),
            r#"
[[bookmarks]]
name = "staging-only"
resource = "deployments"
namespace = "web"
"#,
        )
        .unwrap();
        let loader = config::ConfigLoader::from_dir(Some(dir.clone()));

        let args = Args::try_parse_from(["sofka", "--bookmark", "prod-api"]).unwrap();
        let plan = resolve_startup_plan(&args, &loader, None).unwrap();
        assert_eq!(plan.connect_context.as_deref(), Some("prod-eu"));
        assert!(!plan.context_picker);
        let app::LaunchTarget::Bookmark(bm) = plan.target else {
            panic!("expected bookmark target");
        };
        assert_eq!(bm.context, None);
        assert_eq!(bm.resource, "pods");
        assert_eq!(bm.namespace.as_deref(), Some("checkout"));
        assert_eq!(bm.filter.as_deref(), Some("status!=Running -l app=api"));
        assert_eq!(bm.sort.as_deref(), Some("RESTARTS:desc"));
        assert_eq!(bm.view.as_deref(), Some("xray"));
        assert_eq!(bm.layout.as_deref(), Some("images"));

        let args = Args::try_parse_from([
            "sofka",
            "--bookmark",
            "prod-api",
            "--context",
            "other",
            "-A",
            "--filter",
            "!running",
        ])
        .unwrap();
        let plan = resolve_startup_plan(&args, &loader, Some(("other", "other-cluster"))).unwrap();
        assert_eq!(plan.connect_context.as_deref(), Some("other"));
        let app::LaunchTarget::Bookmark(bm) = plan.target else {
            panic!("expected bookmark target");
        };
        assert_eq!(bm.context, None);
        assert_eq!(bm.namespace.as_deref(), Some(""));
        assert_eq!(bm.filter.as_deref(), Some("!running"));

        let args = Args::try_parse_from([
            "sofka",
            "--bookmark",
            "prod-api",
            "-n",
            "canary",
            "--filter",
            "",
        ])
        .unwrap();
        let plan = resolve_startup_plan(&args, &loader, None).unwrap();
        let app::LaunchTarget::Bookmark(bm) = plan.target else {
            panic!("expected bookmark target");
        };
        assert_eq!(bm.namespace.as_deref(), Some("canary"));
        assert_eq!(bm.filter, None);

        let args = Args::try_parse_from([
            "sofka",
            "--bookmark",
            "staging-only",
            "--context",
            "staging",
        ])
        .unwrap();
        let plan =
            resolve_startup_plan(&args, &loader, Some(("staging", "staging-cluster"))).unwrap();
        assert_eq!(plan.connect_context.as_deref(), Some("staging"));
        let app::LaunchTarget::Bookmark(bm) = plan.target else {
            panic!("expected bookmark target");
        };
        assert_eq!(bm.resource, "deployments");
        assert_eq!(bm.namespace.as_deref(), Some("web"));

        let args = Args::try_parse_from(["sofka", "ctx", "-A", "--filter", "!running"]).unwrap();
        let plan = resolve_startup_plan(&args, &loader, None).unwrap();
        assert!(plan.context_picker);
        assert_eq!(
            plan.target,
            app::LaunchTarget::Resource {
                resource: None,
                namespace: Some(String::new()),
                filter: Some("!running".into()),
            }
        );

        let args = Args::try_parse_from(["sofka", "pods", "--filter", "   "]).unwrap();
        let plan = resolve_startup_plan(&args, &loader, None).unwrap();
        assert_eq!(
            plan.target,
            app::LaunchTarget::Resource {
                resource: Some("pods".into()),
                namespace: None,
                filter: None,
            }
        );

        let args =
            Args::try_parse_from(["sofka", "api-resources", "--filter", "-l app=api"]).unwrap();
        let err = resolve_startup_plan(&args, &loader, None)
            .unwrap_err()
            .to_string();
        assert_eq!(err, app::API_RESOURCES_SELECTOR_WARNING);

        let args = Args::try_parse_from(["sofka", "aliases", "--filter", "-f metadata.name=pods"])
            .unwrap();
        let err = resolve_startup_plan(&args, &loader, None)
            .unwrap_err()
            .to_string();
        assert_eq!(err, app::API_RESOURCES_SELECTOR_WARNING);

        let args = Args::try_parse_from(["sofka", "api-resources", "--filter", "pods"]).unwrap();
        assert!(resolve_startup_plan(&args, &loader, None).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_filter_rejects_consumed_cli_option_flags_including_readonly() {
        for argv in [
            vec!["sofka", "pods", "--filter", "--readonly"],
            vec!["sofka", "pods", "--filter", "--write"],
            vec!["sofka", "pods", "--filter", "-A"],
            vec!["sofka", "pods", "--filter", "-n"],
            vec!["sofka", "pods", "--filter", "--context=prod"],
            vec!["sofka", "pods", "--filter", "--help"],
        ] {
            assert!(
                Args::try_parse_from(argv.clone()).is_err(),
                "expected missing --filter error for {argv:?}"
            );
        }

        let args = Args::try_parse_from(["sofka", "pods", "--filter", "-l app=api", "--readonly"])
            .unwrap();
        assert!(args.readonly);
        assert_eq!(args.filter.as_deref(), Some("-l app=api"));

        let args = Args::try_parse_from([
            "sofka",
            "pods",
            "--filter",
            "-f spec.nodeName=node-1",
            "--readonly",
        ])
        .unwrap();
        assert!(args.readonly);
        assert_eq!(args.filter.as_deref(), Some("-f spec.nodeName=node-1"));

        let args = Args::try_parse_from(["sofka", "pods", "--filter", "\"--readonly\""]).unwrap();
        assert!(!args.readonly);
        assert_eq!(args.filter.as_deref(), Some("\"--readonly\""));
    }
}
