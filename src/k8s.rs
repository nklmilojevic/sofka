//! Kubernetes connectivity: client bootstrap, resource discovery, alias
//! resolution, and async watch streams that feed the in-memory store.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, ListParams};
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::core::{DynamicObject, GroupVersionResource};
use kube::discovery::{ApiResource, Scope};
use kube::runtime::{WatchStreamExt, utils::Backoff, watcher};
use kube::{Client, Config, ResourceExt};
use secrecy::ExposeSecret;
use tokio::sync::Notify;
use tokio::sync::mpsc::Sender;
use tokio::task::JoinHandle;

use crate::diagnostics::Op;
use crate::store::{Msg, WatchFailure, row_key};

pub mod completion;
mod discovery;
pub(crate) mod kubeconfig;
pub mod portforward;
mod proxy;
mod table;

pub(crate) async fn build_client(
    config: Config,
    allow_v1_client_cert: bool,
    no_tls_resumption: bool,
) -> Result<Client> {
    build_exec_client(config, allow_v1_client_cert, no_tls_resumption)
        .await
        .map(|built| built.client)
}

/// A client and the certificate an exec plugin issued for it.
pub struct ExecClient {
    pub client: Client,
    /// DER leaf of the exec-issued certificate. Two clients carry the same
    /// identity only when these match; expiry alone cannot tell.
    certificate: Option<Vec<u8>>,
}

#[cfg(test)]
impl ExecClient {
    pub fn new(client: Client, certificate: &[u8]) -> Self {
        Self {
            client,
            certificate: Some(certificate.to_vec()),
        }
    }

    pub fn token(client: Client) -> Self {
        Self {
            client,
            certificate: None,
        }
    }

    pub fn has_certificate(&self) -> bool {
        self.certificate.is_some()
    }
}

pub(crate) async fn build_exec_client(
    mut config: Config,
    allow_v1_client_cert: bool,
    no_tls_resumption: bool,
) -> Result<ExecClient> {
    config.auth_info.token = config
        .auth_info
        .token
        .filter(|token| !token.expose_secret().is_empty());
    let mut command = String::new();
    if let Some(exec) = &mut config.auth_info.exec {
        // Authentication commands must not read from or write to the TUI terminal.
        exec.interactive_mode = Some(kube::config::ExecInteractiveMode::Never);
        command = exec_command_line(exec);
    }
    let (builder, certificate) = crate::legacy_tls::client_builder_with_certificate(
        config,
        allow_v1_client_cert,
        no_tls_resumption,
    )
    .await
    .map_err(|error| match exec_auth_failure(error.as_ref(), &command) {
        Some(ExecAuthFailure::NeedsInput(needs)) => anyhow::Error::new(needs),
        Some(ExecAuthFailure::Message(message)) => anyhow::anyhow!(message),
        None => error,
    })?;
    let layer =
        tower::util::MapRequestLayer::new(|mut request: http::Request<kube::client::Body>| {
            let watch = request.uri().query().is_some_and(|query| {
                form_urlencoded::parse(query.as_bytes())
                    .any(|(key, value)| key == "watch" && value == "true")
            });
            if watch {
                // Watch responses can contain multiple gzip members, which the client cannot decode.
                request.headers_mut().insert(
                    http::header::ACCEPT_ENCODING,
                    http::HeaderValue::from_static("identity"),
                );
            }
            request
        });
    let auth_errors =
        tower::util::MapErrLayer::new(move |error: tower::BoxError| -> tower::BoxError {
            match exec_auth_failure(error.as_ref(), &command) {
                Some(ExecAuthFailure::NeedsInput(needs)) => std::io::Error::other(needs).into(),
                Some(ExecAuthFailure::Message(message)) => std::io::Error::other(message).into(),
                None => error,
            }
        });
    let client = builder
        .with_layer(&layer)
        .with_layer(&auth_errors)
        .with_layer(&MeterLayer)
        .build();
    Ok(ExecClient {
        client,
        certificate,
    })
}

/// An exec auth plugin stopped because it wanted terminal input, such as an
/// MFA code. sofka runs plugins without a terminal, so the user has to run the
/// command themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecNeedsInput {
    /// The plugin command line as the kubeconfig spells it.
    pub command: String,
    mfa: bool,
}

impl std::fmt::Display for ExecNeedsInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.mfa {
            write!(
                f,
                "MFA code required. Run this in a shell, enter the code, then retry: {}",
                self.command
            )
        } else {
            write!(
                f,
                "Authentication command needs terminal input. Run this in a shell, then retry: {}",
                self.command
            )
        }
    }
}

impl std::error::Error for ExecNeedsInput {}

enum ExecAuthFailure {
    NeedsInput(ExecNeedsInput),
    Message(String),
}

fn contains_ascii_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(word) {
        let start = offset + pos;
        let end = start + word.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn sanitize_exec_stderr(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let redacted = crate::redact::text(&text);
    let clean = crate::diagnostics::printable(&redacted);
    let collapsed = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::text::ellipsize(&collapsed, 200)
}

fn exec_run_stderr<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a [u8]> {
    if let Some(crate::legacy_tls::ExecAuthError::Run { stderr, .. }) =
        error.downcast_ref::<crate::legacy_tls::ExecAuthError>()
    {
        return Some(stderr);
    }
    if let Some(kube::client::AuthError::AuthExecRun { out, .. }) =
        error.downcast_ref::<kube::client::AuthError>()
    {
        return Some(&out.stderr);
    }
    None
}

fn exec_auth_failure(
    error: &(dyn std::error::Error + 'static),
    command: &str,
) -> Option<ExecAuthFailure> {
    if let Some(needs) = exec_needs_input(error) {
        return Some(ExecAuthFailure::NeedsInput(needs.clone()));
    }
    let mut source = Some(error);
    while let Some(error) = source {
        if let Some(raw_stderr) = exec_run_stderr(error) {
            let stderr = String::from_utf8_lossy(raw_stderr).to_ascii_lowercase();
            // The prompt itself, not any mention of MFA: a rejected code or a
            // bad mfa_serial also says "MFA" but asks for nothing.
            let mfa = stderr.contains("enter mfa code");
            return Some(if contains_ascii_word(&stderr, "sso") {
                ExecAuthFailure::Message(
                    "Authentication failed. Run 'aws sso login' for the active AWS profile, then retry."
                        .into(),
                )
            } else if mfa || stderr.contains("/dev/tty") {
                ExecAuthFailure::NeedsInput(ExecNeedsInput {
                    command: command.to_string(),
                    mfa,
                })
            } else {
                let detail = sanitize_exec_stderr(raw_stderr);
                let message = if detail.is_empty() {
                    "Authentication command failed. Log in with your credential provider, then retry."
                        .into()
                } else {
                    format!(
                        "Authentication command failed: {detail}. Log in with your credential provider, then retry."
                    )
                };
                ExecAuthFailure::Message(message)
            });
        }
        source = error.source();
    }
    None
}

/// The plugin that needs terminal input somewhere in `error`'s source chain.
/// Also looks inside `io::Error`s, whose `source` skips the error they wrap.
pub fn exec_needs_input<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a ExecNeedsInput> {
    let mut source = Some(error);
    while let Some(error) = source {
        let inner = error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .map(|inner| inner as &(dyn std::error::Error + 'static));
        if let Some(needs) = [Some(error), inner]
            .into_iter()
            .flatten()
            .find_map(|error| error.downcast_ref::<ExecNeedsInput>())
        {
            return Some(needs);
        }
        source = error.source();
    }
    None
}

fn is_shell_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The exec plugin's command line, for telling the user what to run. The
/// kubeconfig's `env` entries come first as assignments, since they can pick
/// the profile the command runs with. This text ends up on screen and in the
/// log, so the word after a credential-named flag is always redacted (it may
/// look like a flag), as are credential-named variables, and every other word
/// goes through [`crate::redact::credentials`] for URL passwords and inline
/// tokens before it is quoted, so the line stays runnable.
fn exec_command_line(exec: &kube::config::ExecConfig) -> String {
    let redacted = crate::redact::REDACTED;
    let mut words = Vec::new();
    let env_entries: Vec<(&str, &str)> = exec
        .env
        .iter()
        .flatten()
        .filter_map(|var| {
            let name = var.get("name")?.as_str();
            let value = var.get("value")?.as_str();
            if name.is_empty() || name.contains(['=', '\0']) {
                return None;
            }
            Some((name, value))
        })
        .collect();
    let needs_env_prefix = env_entries
        .iter()
        .any(|(name, _)| !is_shell_identifier(name));
    if needs_env_prefix {
        words.push("env".into());
        words.push("--".into());
    }
    for (name, value) in env_entries {
        if is_shell_identifier(name) {
            words.push(if crate::redact::is_credential_key(name) {
                format!("{name}={redacted}")
            } else {
                format!("{name}={}", shell_word(&crate::redact::credentials(value)))
            });
        } else if crate::redact::is_credential_key(name) {
            words.push(shell_word(&format!("{name}={redacted}")));
        } else {
            words.push(shell_word(&format!(
                "{name}={}",
                crate::redact::credentials(value)
            )));
        }
    }
    words.extend(
        exec.command
            .as_deref()
            .map(|command| shell_word(&crate::redact::credentials(command))),
    );
    let mut secret_next = false;
    for arg in exec.args.iter().flatten() {
        if secret_next {
            words.push(redacted.into());
            // A credential flag immediately following another credential flag
            // (e.g. a boolean `--use-token` followed by `--password secret`)
            // still carries a secret in the next word when it lacks `=`.
            secret_next =
                arg.starts_with('-') && crate::redact::is_credential_key(arg) && !arg.contains('=');
        } else if !arg.starts_with('-') || !crate::redact::is_credential_key(arg) {
            words.push(shell_word(&crate::redact::credentials(arg)));
        } else if let Some((flag, _)) = arg.split_once('=') {
            words.push(format!("{}={redacted}", shell_word(flag)));
        } else {
            words.push(shell_word(arg));
            secret_next = true;
        }
    }
    words.join(" ")
}

fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@,+%".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// The argument that makes sofka run the rest of its arguments as a detached
/// exec auth plugin. See [`run_detached`].
pub const EXEC_DETACHED_ARG: &str = "--exec-detached";

/// Inspect `NO_PROXY` / `no_proxy` without mutating the process environment
/// and return a warning for each active variable that contains unrecognized
/// non-empty entries.
pub fn check_no_proxy_env() -> Vec<String> {
    proxy::check_env()
}

/// Non-mutating compatibility wrapper around [`check_no_proxy_env`].
///
/// # Safety
///
/// Kept `unsafe` for signature compatibility with existing callers; does not
/// modify the process environment.
pub unsafe fn sanitize_no_proxy_env() -> Vec<String> {
    proxy::check_env()
}

#[cfg(unix)]
static DETACH_EXEC_PLUGINS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

#[cfg(unix)]
pub(crate) fn should_detach_exec_plugins() -> bool {
    DETACH_EXEC_PLUGINS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Keep exec auth plugins in the current process group instead of calling
/// `setsid()` per plugin. Used by the completion worker, which already runs
/// inside its own detached session and kills `-pgid` on timeout/exit.
#[cfg(unix)]
pub fn keep_exec_plugins_in_process_group() {
    DETACH_EXEC_PLUGINS.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Retained for startup call-site compatibility; exec auth plugins now detach
/// directly via Unix `pre_exec(setsid)` without re-execing the sofka binary.
pub fn detach_exec_plugins(_exe: std::path::PathBuf) {}

/// Run `argv` in a new session with no controlling terminal, replacing this
/// process. Only returns if the command cannot be started.
#[cfg(unix)]
pub fn run_detached(argv: &[std::ffi::OsString]) -> std::io::Error {
    use std::os::unix::process::CommandExt;

    let Some((command, args)) = argv.split_first() else {
        return std::io::Error::other("no exec plugin command");
    };
    // SAFETY: setsid has no preconditions; it fails only when this process
    // already leads a process group, which leaves the terminal attached.
    if unsafe { libc::setsid() } == -1 {
        return std::io::Error::last_os_error();
    }
    std::process::Command::new(command).args(args).exec()
}

/// Why a connection could not be made, as the UI needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError {
    pub message: String,
    /// The exec auth plugin wanted terminal input; see [`ExecNeedsInput`].
    pub needs_input: bool,
}

impl From<&anyhow::Error> for ConnectError {
    fn from(error: &anyhow::Error) -> Self {
        Self {
            message: error.to_string(),
            needs_input: exec_needs_input(error.as_ref()).is_some(),
        }
    }
}

impl From<String> for ConnectError {
    fn from(message: String) -> Self {
        Self {
            message,
            needs_input: false,
        }
    }
}

impl From<&str> for ConnectError {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Run the exec auth plugin of `context` (the current context when `None`)
/// attached to the terminal, so it can prompt for an MFA code or a login.
/// Its credential output goes to /dev/null: the plugin is expected to cache what
/// it obtained, as the AWS CLI does for assumed roles, so the next detached
/// run succeeds without input. Call only while sofka is not drawing.
pub async fn authenticate_interactively(context: Option<&str>) -> Result<()> {
    authenticate_interactively_until(context, std::future::pending()).await
}

pub(crate) async fn authenticate_interactively_until(
    context: Option<&str>,
    cancelled: impl std::future::Future<Output = ()>,
) -> Result<()> {
    let kubeconfig = Kubeconfig::read().context("reading kubeconfig")?;
    let options = KubeConfigOptions {
        context: context.map(str::to_string),
        cluster: None,
        user: None,
    };
    let config = kubeconfig::from_custom(kubeconfig, &options).context("building config")?;
    let exec = config
        .auth_info
        .exec
        .context("the context does not use an exec auth plugin")?;
    run_exec_interactively(&exec, cancelled).await
}

async fn run_exec_interactively(
    exec: &kube::config::ExecConfig,
    cancelled: impl std::future::Future<Output = ()>,
) -> Result<()> {
    if exec.interactive_mode == Some(kube::config::ExecInteractiveMode::Never) {
        anyhow::bail!("the kubeconfig sets interactiveMode: Never for this exec plugin");
    }
    let command = exec
        .command
        .as_deref()
        .context("the exec auth plugin has no command")?;
    let mut spec = serde_json::json!({ "interactive": true });
    if exec.provide_cluster_info
        && let Some(cluster) = &exec.cluster
    {
        spec["cluster"] = serde_json::to_value(cluster)?;
    }
    let info = serde_json::json!({
        "apiVersion": exec.api_version,
        "kind": "ExecCredential",
        "spec": spec,
    });
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(exec.args.iter().flatten())
        .envs(
            exec.env
                .iter()
                .flatten()
                .filter_map(|var| Some((var.get("name")?, var.get("value")?))),
        )
        .env("KUBERNETES_EXEC_INFO", info.to_string())
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    for name in exec.drop_env.iter().flatten() {
        cmd.env_remove(name);
    }
    let mut child = cmd.spawn().with_context(|| format!("running {command}"))?;
    let status = tokio::select! {
        biased;
        _ = cancelled => {
            child.kill().await?;
            anyhow::bail!("Authentication stopped.");
        }
        result = child.wait() => result.with_context(|| format!("running {command}"))?,
    };
    if !status.success() {
        anyhow::bail!("{} exited with {status}", exec_command_line(exec));
    }
    Ok(())
}

/// What a failed watch request ran into, judged from the error's source
/// chain rather than its text.
fn watch_failure(error: &watcher::Error) -> WatchFailure {
    if exec_needs_input(error).is_some() {
        return WatchFailure::NeedsInput;
    }
    if credentials_refused(error) {
        return WatchFailure::CredentialsRefused;
    }
    if matches!(
        error,
        watcher::Error::WatchError(_) | watcher::Error::NoResourceVersion
    ) {
        return WatchFailure::Response;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = source {
        if matches!(
            error.downcast_ref::<kube::Error>(),
            Some(kube::Error::Api(_))
        ) {
            return WatchFailure::Response;
        }
        source = error.source();
    }
    WatchFailure::NoResponse
}

/// Whether the server refused the client's credentials: an Unauthorized
/// status, or a TLS alert rejecting the client certificate. An outage or a
/// forbidden resource is something else, and renewing would not help.
pub(crate) fn credentials_refused(error: &(dyn std::error::Error + 'static)) -> bool {
    use rustls::AlertDescription as Alert;
    let mut source = Some(error);
    while let Some(error) = source {
        // Both carry the status boxed, so it never shows up on its own in
        // the source chain.
        let status = match error.downcast_ref::<kube::Error>() {
            Some(kube::Error::Api(status)) => Some(status),
            _ => match error.downcast_ref::<watcher::Error>() {
                Some(watcher::Error::WatchError(status)) => Some(status),
                _ => None,
            },
        };
        if status.is_some_and(|status| status.code == 401) {
            return true;
        }
        if let Some(rustls::Error::AlertReceived(alert)) = error.downcast_ref::<rustls::Error>()
            && matches!(
                alert,
                Alert::BadCertificate
                    | Alert::UnsupportedCertificate
                    | Alert::CertificateRevoked
                    | Alert::CertificateExpired
                    | Alert::CertificateUnknown
                    | Alert::CertificateRequired
            )
        {
            return true;
        }
        // rustls reports through `io::Error`, whose `source` skips the
        // error it wraps.
        if let Some(inner) = error
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
            && credentials_refused(inner)
        {
            return true;
        }
        source = error.source();
    }
    false
}

/// Times every Kubernetes API request into [`crate::diagnostics`] and, at
/// `debug`, logs one line per request.
///
/// Latency is measured to response *headers*, not to the end of the body: a
/// watch's body stays open for the life of the view, and a list's decode time
/// belongs to us rather than to the API server.
#[derive(Clone, Copy)]
struct MeterLayer;

impl<S> tower::Layer<S> for MeterLayer {
    type Service = Meter<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Meter { inner }
    }
}

#[derive(Clone)]
struct Meter<S> {
    inner: S,
}

impl<S, B> tower::Service<http::Request<kube::client::Body>> for Meter<S>
where
    S: tower::Service<http::Request<kube::client::Body>, Response = http::Response<B>>,
    S::Error: std::fmt::Display,
    // kube's default stack is a `BoxService`, whose future is already pinned on
    // the heap. Requiring `Unpin` inherits that and lets the wrapper project
    // safely, so metering adds no allocation of its own.
    S::Future: Unpin,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Metered<S::Future>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<kube::client::Body>) -> Self::Future {
        let uri = request.uri();
        let path = uri.path();
        let op = Op::classify(request.method(), path, uri.query());
        crate::log_debug!(
            "request.start",
            op = op.as_str(),
            method = request.method(),
            path = path
        );
        Metered::new(self.inner.call(request), op)
    }
}

/// The in-flight half of [`Meter`]: records the elapsed time once, either when
/// the response arrives or when its caller cancels the request.
struct Metered<F> {
    inner: F,
    op: Op,
    start: Instant,
    completed: bool,
}

impl<F> Metered<F> {
    fn new(inner: F, op: Op) -> Self {
        Self {
            inner,
            op,
            start: Instant::now(),
            completed: false,
        }
    }
}

impl<F, B, E> Future for Metered<F>
where
    F: Future<Output = Result<http::Response<B>, E>> + Unpin,
    E: std::fmt::Display,
{
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        // Safe projection: every field is `Unpin`, so `Self` is too.
        let this = self.get_mut();
        let result = match Pin::new(&mut this.inner).poll(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(result) => result,
        };
        this.completed = true;
        let elapsed = this.start.elapsed();
        let ok = result
            .as_ref()
            .is_ok_and(|response| !response.status().is_server_error());
        crate::diagnostics::record(this.op, elapsed, ok);
        match &result {
            Ok(response) => crate::log_debug!(
                "request.done",
                op = this.op.as_str(),
                status = response.status().as_u16(),
                ms = elapsed.as_millis()
            ),
            Err(e) => crate::log_warn!(
                "request.failed",
                op = this.op.as_str(),
                ms = elapsed.as_millis(),
                error = e
            ),
        }
        Poll::Ready(result)
    }
}

impl<F> Drop for Metered<F> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.completed = true;
        let elapsed = self.start.elapsed();
        crate::diagnostics::record(self.op, elapsed, false);
        crate::log_warn!(
            "request.cancelled",
            op = self.op.as_str(),
            ms = elapsed.as_millis()
        );
    }
}

/// Outcome of [`Cluster::probe_watch`].
pub enum WatchProbe {
    /// The resource is not in this cluster's discovery.
    Unresolved,
    Ran {
        /// Time until the initial sync and watch headers arrive; `None` on failure.
        synced: Option<Duration>,
        /// Objects in the initial list.
        objects: usize,
        /// RBAC refused the watch, so the view would poll with a list
        /// every [`POLL_INTERVAL`] instead.
        polling: bool,
        errors: usize,
        last_error: Option<String>,
    },
}

/// A resolvable Kubernetes resource type.
#[derive(Clone)]
pub struct Kind {
    pub ar: ApiResource,
    pub namespaced: bool,
    pub scalable: bool,
}

/// A discovered API resource with the metadata the `:api-resources` browser shows.
#[derive(Clone)]
pub struct DiscoveredResource {
    pub kind: Kind,
    pub short_names: Vec<String>,
    pub listable: bool,
}

/// An `Api` for `ar` in `namespace`, where `""` means every namespace. A
/// cluster-scoped resource ignores the namespace.
pub fn dynamic_api(
    client: Client,
    ar: &ApiResource,
    namespaced: bool,
    namespace: &str,
) -> Api<DynamicObject> {
    let scope = if namespaced {
        Scope::Namespaced
    } else {
        Scope::Cluster
    };
    Api::dynamic(client, ar, &scope).constrain(namespace)
}

impl Kind {
    /// An `Api` for this kind in `namespace`. See [`dynamic_api`].
    pub fn api(&self, client: Client, namespace: &str) -> Api<DynamicObject> {
        dynamic_api(client, &self.ar, self.namespaced, namespace)
    }

    pub fn resource_key(&self) -> GroupVersionResource {
        GroupVersionResource::gvr(&self.ar.group, &self.ar.version, &self.ar.plural)
    }

    pub fn title(&self) -> String {
        if self.ar.group.is_empty() {
            self.ar.plural.clone()
        } else {
            format!("{}.{}", self.ar.plural, self.ar.group)
        }
    }

    /// Whether this kind comes from a custom API group (a CRD or third-party
    /// aggregated API) rather than one Kubernetes ships with. Custom kinds own
    /// their name in the command palette even when a built-in command shares
    /// it (`:snapshots` with a snapshots.* CRD installed); built-in Kubernetes
    /// API groups don't get that priority.
    pub fn is_custom(&self) -> bool {
        let group = self.ar.group.as_str();
        !group.is_empty()
            && !group.ends_with(".k8s.io")
            && !matches!(
                group,
                "apps" | "batch" | "policy" | "autoscaling" | "extensions"
            )
    }
}

/// Connection + discovery context for a cluster.
pub struct Cluster {
    pub client: Client,
    pub context: String,
    /// Kubeconfig cluster name referenced by `context` (empty when unknown,
    /// e.g. in-cluster). Keys per-cluster config overrides.
    pub cluster_name: String,
    pub cluster_url: String,
    /// Kubernetes API-server revision (`gitVersion` from `/version`). Empty
    /// when disconnected or when the optional version request fails.
    pub server_version: String,
    pub default_namespace: String,
    /// Namespace explicitly set in the kubeconfig context, without a fallback.
    pub context_namespace: Option<String>,
    /// Context name to pass to `kubectl` shell-outs (`--context`). `None` when
    /// we connected without a named kubeconfig context (e.g. in-cluster), in
    /// which case kubectl falls back to its own default.
    cli_context: Option<String>,
    /// lookup key (alias/plural/kind, lowercased) -> Kind
    registry: HashMap<String, Kind>,
    /// Previous `registry` value for each active user alias (`None` when the
    /// alias introduced a new key), so `:reload` can remove deleted aliases
    /// and restore shadowed built-in/discovered entries.
    user_alias_backups: HashMap<String, Option<Kind>>,
    /// stable, de-duplicated list of plural names for completion
    pub catalog: Vec<String>,
    /// discovered resources with short names and list capability
    discovered: Vec<DiscoveredResource>,
    /// False for the placeholder built by [`Cluster::disconnected`] when the
    /// current context is unreachable at launch — the app then starts in the
    /// context picker instead of a resource view.
    pub connected: bool,
    /// Explicit consent for v1 client certificates, retained for this run.
    pub allow_v1_client_cert: bool,
    /// Disable TLS session resumption for all clients in this run.
    pub no_tls_resumption: bool,
    /// Per-API-group support for Kubernetes streaming-list watch startup:
    /// unknown, supported, or unsupported. Shared by all view watches so one
    /// aggregated API group rejecting `sendInitialEvents` only falls back for
    /// that group without disabling streaming lists for core/built-in groups.
    streaming_lists: Arc<StreamingLists>,
    pub child_kinds: Vec<Kind>,
    pub discovery_warnings: Vec<String>,
    pub discovery_fallback: Option<String>,
    /// Config the client was built from, kept while the client holds an
    /// exec-issued certificate so the plugin can issue the next one.
    credential_source: Option<Config>,
    /// DER leaf of the client's exec-issued certificate.
    exec_certificate: Option<Vec<u8>>,
}

const STREAMING_UNKNOWN: u8 = 0;
const STREAMING_SUPPORTED: u8 = 1;
const STREAMING_UNSUPPORTED: u8 = 2;

#[derive(Default)]
struct StreamingLists(std::sync::RwLock<HashMap<String, u8>>);

impl StreamingLists {
    fn get(&self, group: &str) -> u8 {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(group)
            .copied()
            .unwrap_or(STREAMING_UNKNOWN)
    }

    fn mark_unsupported(&self, group: &str) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(group.to_owned(), STREAMING_UNSUPPORTED);
    }

    fn mark_supported_if_unknown(&self, group: &str) {
        let mut map = self.0.write().unwrap_or_else(|e| e.into_inner());
        map.entry(group.to_owned())
            .and_modify(|state| {
                if *state == STREAMING_UNKNOWN {
                    *state = STREAMING_SUPPORTED;
                }
            })
            .or_insert(STREAMING_SUPPORTED);
    }
}

fn disconnected_client() -> Client {
    let service = tower::service_fn(|_req: http::Request<kube::client::Body>| async {
        Err::<http::Response<kube::client::Body>, std::io::Error>(std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "not connected to a cluster",
        ))
    });
    Client::new(service, "default")
}
#[cfg(not(test))]
const VERSION_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const VERSION_TIMEOUT: Duration = Duration::from_millis(50);
const SERVER_VERSION_MAX_CHARS: usize = 128;

/// API metadata is remote input and reaches both the TUI and plain terminal
/// output. Drop terminal control characters once at ingestion, then bound the
/// value so every downstream sink can safely render the stored revision.
fn sanitize_server_version(version: &str) -> String {
    let visible: String = version.chars().filter(|c| !c.is_control()).collect();
    crate::text::ellipsize(&visible, SERVER_VERSION_MAX_CHARS)
}

/// What the kubeconfig says about contexts, from one read: every context by
/// the normalized server URL it talks to, and every context with its cluster
/// entry name in file order. The two answer different questions — a
/// server-URL destination and a name destination — and must come from the
/// same snapshot of the file, so they are built together.
///
/// Two contexts may point at one cluster (a short alias next to the full
/// name). `by_server` keeps whichever came last; `clusters` keeps both.
///
/// Only contexts that can connect are in either: a context whose cluster
/// entry is missing or has no server is left out, so a stale
/// `eks-prod-general` context does not outrank a working `prod` alias.
#[derive(Debug, Clone, Default)]
pub struct ContextIndex {
    pub by_server: HashMap<String, String>,
    pub clusters: Vec<(String, String)>,
    /// Context → normalized server, aliases included.
    pub server_by_context: HashMap<String, String>,
}

impl ContextIndex {
    /// Read once by callers that resolve several destinations, so the file is
    /// not parsed per lookup and never on a worker thread mid-gather.
    pub fn read() -> Self {
        Kubeconfig::read()
            .map(|config| Self::from_kubeconfig(&config))
            .unwrap_or_default()
    }

    pub fn from_kubeconfig(config: &Kubeconfig) -> Self {
        let servers: HashMap<&str, String> = config
            .clusters
            .iter()
            .filter_map(|c| {
                let server = c.cluster.as_ref()?.server.as_deref()?;
                Some((c.name.as_str(), normalize_server(server)))
            })
            .collect();
        let mut index = Self::default();
        for c in &config.contexts {
            let Some(cluster) = c.context.as_ref().map(|ctx| ctx.cluster.clone()) else {
                continue;
            };
            let Some(server) = servers.get(cluster.as_str()).filter(|s| !s.is_empty()) else {
                continue;
            };
            index.by_server.insert(server.clone(), c.name.clone());
            index
                .server_by_context
                .insert(c.name.clone(), server.clone());
            index.clusters.push((c.name.clone(), cluster));
        }
        index
    }
}

/// An API-server URL reduced to a comparable form, so the same cluster written
/// with a stray trailing slash or in mixed case still matches.
pub(crate) fn normalize_server(server: &str) -> String {
    server.trim().trim_end_matches('/').to_lowercase()
}

#[derive(Debug)]
pub struct MissingCurrentContext;

impl std::fmt::Display for MissingCurrentContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let source = std::env::var_os("KUBECONFIG")
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| "~/.kube/config".into());
        write!(
            f,
            "no current-context in {source}; use --context <name> or run sofka ctx to select a context"
        )
    }
}

impl std::error::Error for MissingCurrentContext {}

impl Cluster {
    pub async fn connect(allow_v1_client_cert: bool, no_tls_resumption: bool) -> Result<Self> {
        let loaded = kubeconfig::load(None)?;
        Self::from_config(
            loaded.config,
            loaded.context,
            loaded.cli_context,
            loaded.cluster_name,
            loaded.context_namespace,
            allow_v1_client_cert,
            no_tls_resumption,
        )
        .await
    }

    /// Connect using a specific kubeconfig context (for the `:ctx` switcher).
    pub async fn connect_context(
        name: &str,
        allow_v1_client_cert: bool,
        no_tls_resumption: bool,
    ) -> Result<Self> {
        let loaded = kubeconfig::load(Some(name))?;
        Self::from_config(
            loaded.config,
            loaded.context,
            loaded.cli_context,
            loaded.cluster_name,
            loaded.context_namespace,
            allow_v1_client_cert,
            no_tls_resumption,
        )
        .await
    }

    async fn from_config(
        config: Config,
        context: String,
        cli_context: Option<String>,
        cluster_name: String,
        context_namespace: Option<String>,
        allow_v1_client_cert: bool,
        no_tls_resumption: bool,
    ) -> Result<Self> {
        let cluster_url = config.cluster_url.to_string();
        let default_namespace = config.default_namespace.clone();
        let source = config.clone();
        let ExecClient {
            client,
            certificate: exec_certificate,
        } = build_exec_client(config, allow_v1_client_cert, no_tls_resumption)
            .await
            .context("building kube client")?;
        let credential_source = client.valid_until().is_some().then_some(source);
        let version_client = client.clone();

        let mut cluster = Self {
            client,
            context_namespace,
            context,
            cluster_name,
            cluster_url,
            server_version: String::new(),
            default_namespace,
            cli_context,
            registry: HashMap::new(),
            user_alias_backups: HashMap::new(),
            catalog: Vec::new(),
            discovered: Vec::new(),
            connected: true,
            allow_v1_client_cert,
            no_tls_resumption,
            streaming_lists: Arc::new(StreamingLists::default()),
            child_kinds: Vec::new(),
            discovery_warnings: Vec::new(),
            discovery_fallback: None,
            credential_source,
            exec_certificate,
        };
        // Version is useful metadata, not a connectivity prerequisite. Fetch
        // it alongside discovery so it adds no serial startup latency, and
        // keep the cluster usable if an unusual API proxy rejects `/version`.
        let version = tokio::time::timeout(VERSION_TIMEOUT, version_client.apiserver_version());
        let (discovery, version) = tokio::join!(cluster.discover(), version);
        if let Err(e) = &discovery {
            crate::log_error!(
                "cluster.connect.failed",
                context = cluster.context,
                error = format!("{e:#}")
            );
        }
        discovery?;
        if let Ok(Ok(info)) = version {
            cluster.server_version = sanitize_server_version(&info.git_version);
        }
        crate::log_info!(
            "cluster.connected",
            context = cluster.context,
            cluster = cluster.cluster_name,
            server = cluster.cluster_url,
            k8s = cluster.server_version,
            kinds = cluster.catalog.len()
        );
        Ok(cluster)
    }

    /// A placeholder for launching when the current context's API server is
    /// unreachable (k9s drops you into the context picker in this situation
    /// instead of exiting). Identity fields come straight from the kubeconfig
    /// so the header still names the broken context; the offline client fails
    /// immediately without loading the OS TLS root store.
    /// `requested` is the `--context` flag when the failed connect targeted a
    /// named context, so the header names what the user asked for instead of
    /// the kubeconfig current-context.
    pub fn disconnected(requested: Option<&str>) -> Self {
        let kubeconfig = Kubeconfig::read().ok();
        let context = requested
            .map(str::to_owned)
            .or_else(|| kubeconfig.as_ref().and_then(|k| k.current_context.clone()))
            .unwrap_or_default();
        let cluster_name = kubeconfig
            .as_ref()
            .and_then(|k| {
                k.contexts
                    .iter()
                    .find(|c| c.name == context)?
                    .context
                    .as_ref()
                    .map(|c| c.cluster.clone())
            })
            .unwrap_or_default();
        let cluster_url = kubeconfig
            .as_ref()
            .and_then(|k| {
                k.clusters
                    .iter()
                    .find(|c| c.name == cluster_name)?
                    .cluster
                    .as_ref()?
                    .server
                    .clone()
            })
            .unwrap_or_default();
        let client = disconnected_client();
        Self {
            client,
            cli_context: (!context.is_empty()).then(|| context.clone()),
            context_namespace: kubeconfig
                .as_ref()
                .and_then(|k| context_namespace_from(k, Some(context.as_str()))),
            context,
            cluster_name,
            cluster_url,
            server_version: String::new(),
            default_namespace: "default".into(),
            registry: HashMap::new(),
            user_alias_backups: HashMap::new(),
            catalog: Vec::new(),
            discovered: Vec::new(),
            connected: false,
            allow_v1_client_cert: false,
            no_tls_resumption: false,
            streaming_lists: Arc::new(StreamingLists::default()),
            child_kinds: Vec::new(),
            discovery_warnings: Vec::new(),
            discovery_fallback: None,
            credential_source: None,
            exec_certificate: None,
        }
    }

    /// When the client's exec-issued certificate expires. kube-rs records the
    /// expiry but leaves renewal to the caller.
    pub fn credential_expiry(&self) -> Option<Timestamp> {
        *self.client.valid_until()
    }

    /// An async job that runs the exec plugin again and builds a client with
    /// the certificate it returns, or `None` when the client has none to renew.
    pub fn credential_renewal(
        &self,
    ) -> Option<Pin<Box<dyn Future<Output = Result<ExecClient>> + Send>>> {
        let config = self.credential_source.clone()?;
        let allow_v1_client_cert = self.allow_v1_client_cert;
        let no_tls_resumption = self.no_tls_resumption;
        Some(Box::pin(async move {
            build_exec_client(config, allow_v1_client_cert, no_tls_resumption).await
        }))
    }

    /// Whether `renewed` presents the certificate this client already sends.
    pub fn has_certificate_of(&self, renewed: &ExecClient) -> bool {
        renewed.certificate.is_some() && renewed.certificate == self.exec_certificate
    }

    /// Whether the client came from an exec plugin that can issue a new one.
    pub fn renews_credentials(&self) -> bool {
        self.credential_source.is_some()
    }

    /// Switch to a client built with a renewed exec certificate.
    pub fn install_exec_client(&mut self, renewed: ExecClient) {
        self.client = renewed.client;
        self.exec_certificate = renewed.certificate;
    }

    /// Context name to pass to `kubectl` (`--context`), when known. Keeps
    /// shell-outs (edit/describe/exec/attach) on the same cluster
    /// sofka is connected to, even after an in-app `:ctx` switch.
    pub fn kubectl_context(&self) -> Option<&str> {
        self.cli_context.as_deref()
    }

    pub fn rename_cli_context(&mut self, old: &str, new: &str) {
        if self.cli_context.as_deref() == Some(old) {
            self.cli_context = Some(new.to_string());
        }
    }

    /// All context names from the kubeconfig.
    /// Context names from the kubeconfig. A read/parse failure is an error,
    /// not an empty list — "no contexts" and "your kubeconfig is invalid"
    /// must not look the same in the picker.
    pub fn list_contexts() -> Result<Vec<String>, String> {
        Kubeconfig::read()
            .map(|k| k.contexts.into_iter().map(|c| c.name).collect())
            .map_err(|e| format!("reading kubeconfig: {e}"))
    }

    /// Kubeconfig contexts paired with their cluster names (empty when a
    /// context names none), from one kubeconfig read.
    pub fn list_context_clusters() -> Result<Vec<(String, String)>, String> {
        Kubeconfig::read()
            .map(|k| {
                k.contexts
                    .into_iter()
                    .map(|c| {
                        let cluster = c.context.map(|ctx| ctx.cluster).unwrap_or_default();
                        (c.name, cluster)
                    })
                    .collect()
            })
            .map_err(|e| format!("reading kubeconfig: {e}"))
    }

    /// The kubeconfig context served by `server`, if any.
    ///
    /// Argo CD records a destination as the API-server URL of the target
    /// cluster, which is the same string a kubeconfig holds for it, so the two
    /// can be matched directly — no Argo CD cluster Secret needs reading, and
    /// no credentials are involved.
    pub fn context_for_server(server: &str) -> Option<String> {
        ContextIndex::read()
            .by_server
            .remove(&normalize_server(server))
    }

    /// Merge user-defined aliases (alias -> canonical) into the registry.
    pub fn add_aliases(&mut self, aliases: &HashMap<String, String>) {
        let resolved: Vec<(String, Kind)> = aliases
            .iter()
            .filter_map(|(alias, target)| {
                self.registry
                    .get(&target.to_lowercase())
                    .cloned()
                    .map(|k| (alias.to_lowercase(), k))
            })
            .collect();
        for (alias, kind) in resolved {
            self.user_alias_backups
                .entry(alias.clone())
                .or_insert_with(|| self.registry.get(&alias).cloned());
            self.registry.insert(alias, kind);
        }
    }

    /// Replace any previously applied user-defined aliases with `aliases`,
    /// restoring built-in or discovered entries they shadowed.
    pub fn set_user_aliases(&mut self, aliases: &HashMap<String, String>) {
        for (alias, previous) in self.user_alias_backups.drain() {
            match previous {
                Some(kind) => {
                    self.registry.insert(alias, kind);
                }
                None => {
                    self.registry.remove(&alias);
                }
            }
        }
        self.add_aliases(aliases);
    }

    /// Index resource names and short names from API discovery.
    async fn discover(&mut self) -> Result<()> {
        // Aggregated discovery needs two requests and tolerates stale APIService
        // entries. Legacy discovery is used when negotiation fails.
        let discovered = rediscover(&self.client).await?;
        self.apply_discovery(discovered);
        Ok(())
    }

    /// Rebuild the registry, catalog, child kinds and discovery warnings from
    /// a discovery result. User aliases are not carried over; re-apply them
    /// with [`Self::set_user_aliases`] or [`Self::add_aliases`].
    pub fn apply_discovery(&mut self, discovery: Discovery) {
        let discovered = discovery.0;
        self.child_kinds = discovered.child_kinds;
        self.discovery_warnings = discovered.skipped;
        self.discovery_fallback = discovered.fallback;
        self.registry.clear();
        self.user_alias_backups.clear();
        self.register_resources(discovered.resources);
    }

    fn register_resources(&mut self, mut resources: Vec<discovery::Resource>) {
        // Higher priority groups claim bare names, kinds, and short names
        // first. Alphabetical group order makes collisions between
        // equal-priority groups deterministic and consistent across bare names
        // and short names.
        resources.sort_by(|a, b| {
            group_priority(&b.kind.ar.group)
                .cmp(&group_priority(&a.kind.ar.group))
                .then_with(|| a.kind.ar.group.cmp(&b.kind.ar.group))
                .then_with(|| a.kind.ar.plural.cmp(&b.kind.ar.plural))
        });
        let mut catalog = Vec::new();
        self.discovered = resources
            .iter()
            .map(|r| DiscoveredResource {
                kind: r.kind.clone(),
                short_names: r.short_names.clone(),
                listable: r.listable,
            })
            .collect();
        for resource in &resources {
            let kind = &resource.kind;
            let ar = &kind.ar;
            let plural = ar.plural.to_lowercase();
            if plural.is_empty() {
                continue;
            }
            catalog.push(plural.clone());
            if !ar.group.is_empty() {
                let qualified = format!("{}.{}", plural, ar.group);
                self.registry.insert(qualified.clone(), kind.clone());
                catalog.push(qualified);
            }
        }
        // Insert bare plurals and kinds in the same descending priority /
        // ascending group order as short names, so bare names and short names
        // always agree on which group owns a collision.
        for resource in &resources {
            let kind = &resource.kind;
            let plural = kind.ar.plural.to_lowercase();
            let kind_lc = kind.ar.kind.to_lowercase();
            if !plural.is_empty() {
                self.registry.entry(plural).or_insert_with(|| kind.clone());
            }
            if !kind_lc.is_empty() {
                self.registry.entry(kind_lc).or_insert_with(|| kind.clone());
            }
        }
        catalog.sort();
        catalog.dedup();
        self.catalog = catalog;

        // Built-in short aliases (k9s-style), resolved against the registry.
        for (alias, target) in ALIASES {
            if let Some(k) = self.registry.get(*target).cloned() {
                self.registry.entry((*alias).to_string()).or_insert(k);
            }
        }
        for resource in resources {
            for alias in resource.short_names {
                if !alias.is_empty() {
                    self.registry
                        .entry(alias.to_lowercase())
                        .or_insert_with(|| resource.kind.clone());
                }
            }
        }
    }

    pub fn resolve(&self, input: &str) -> Option<Kind> {
        let key = input.trim().trim_start_matches(':').to_lowercase();
        self.registry.get(&key).cloned()
    }

    /// Discovered API resources for the current cluster.
    pub fn discovered_resources(&self) -> &[DiscoveredResource] {
        &self.discovered
    }

    /// Working aliases (API short names, built-in shorthands, and user
    /// `[aliases]`) that resolve to `kind`, sorted and deduplicated.
    pub fn aliases_for(&self, kind: &Kind) -> Vec<String> {
        let plural = kind.ar.plural.to_lowercase();
        let singular = kind.ar.kind.to_lowercase();
        let qualified = (!kind.ar.group.is_empty())
            .then(|| format!("{plural}.{}", kind.ar.group.to_lowercase()));
        let mut aliases: Vec<String> = self
            .registry
            .iter()
            .filter(|(key, target)| {
                target.ar.group == kind.ar.group
                    && target.ar.version == kind.ar.version
                    && target.ar.plural == kind.ar.plural
                    && target.ar.kind == kind.ar.kind
                    && *key != &plural
                    && *key != &singular
                    && qualified.as_ref() != Some(*key)
            })
            .map(|(key, _)| key.clone())
            .collect();
        aliases.sort();
        aliases.dedup();
        aliases
    }

    /// Resolve a kind within an API group, as an `ownerReference` names it
    /// (`kind` + the group of its `apiVersion`), so a kind name shared by
    /// several groups lands on the right one. "" is the core group.
    /// Every kind the cluster knows, keyed by lowercased `(kind, group)` and
    /// mapped to its lowercased plural.
    ///
    /// For callers that must resolve kinds off-thread, where the registry isn't
    /// available. Keyed by group as well as kind because kind names collide
    /// across groups (`Service` in core and in `serving.knative.dev`), and
    /// resolving one to the other's plural would open the wrong object.
    pub fn kind_plurals(&self) -> HashMap<(String, String), String> {
        self.registry
            .values()
            .map(|k| {
                (
                    (k.ar.kind.to_lowercase(), k.ar.group.to_lowercase()),
                    k.ar.plural.to_lowercase(),
                )
            })
            .collect()
    }

    /// Whether each discovered kind is namespaced, keyed by lowercased
    /// `(group, plural)`.
    pub fn resource_scopes(&self) -> HashMap<(String, String), bool> {
        self.registry
            .values()
            .map(|k| {
                (
                    (k.ar.group.to_lowercase(), k.ar.plural.to_lowercase()),
                    k.namespaced,
                )
            })
            .collect()
    }

    pub fn resolve_in_group(&self, kind: &str, group: &str) -> Option<Kind> {
        let mut found: Vec<&Kind> = self
            .registry
            .values()
            .filter(|k| {
                k.ar.kind.eq_ignore_ascii_case(kind) && k.ar.group.eq_ignore_ascii_case(group)
            })
            .collect();
        found.sort_by(|a, b| a.ar.api_version.cmp(&b.ar.api_version));
        found.first().cloned().cloned()
    }

    /// Spawn a watch task for `kind` in `namespace` ("" = all namespaces),
    /// optionally scoped by a label and/or field selector (used for drill-down,
    /// e.g. deployment -> its pods, or node -> pods on that node).
    /// Messages are tagged with `gen` so the UI can drop stale streams.
    pub fn spawn_watch(
        &self,
        kind: &Kind,
        namespace: &str,
        labels: Option<String>,
        fields: Option<String>,
        generation: u64,
        tx: Sender<Msg>,
    ) -> JoinHandle<()> {
        let watch_failed = Arc::new(AtomicBool::new(false));
        let recovered_flag = Arc::new(AtomicBool::new(false));
        let recovered_notify = Arc::new(Notify::new());
        let client = watch_status_client(
            self.client.clone(),
            Arc::clone(&watch_failed),
            Arc::clone(&recovered_flag),
            Arc::clone(&recovered_notify),
        );
        let api = kind.api(client, namespace);
        let mut cfg = watcher::Config::default().any_semantic();
        if let Some(l) = labels {
            cfg = cfg.labels(&l);
        }
        if let Some(f) = fields {
            cfg = cfg.fields(&f);
        }
        spawn_watch_task(
            api,
            kind.ar.group.clone(),
            kind.ar.plural.clone(),
            namespace.to_string(),
            cfg,
            Arc::clone(&self.streaming_lists),
            watch_failed,
            recovered_flag,
            recovered_notify,
            generation,
            tx,
        )
    }

    pub fn spawn_server_table(
        &self,
        kind: &Kind,
        namespace: &str,
        labels: Option<String>,
        fields: Option<String>,
        generation: u64,
        tx: Sender<Msg>,
    ) -> JoinHandle<()> {
        let api = kind.api(self.client.clone(), namespace);
        table::spawn(
            self.client.clone(),
            api.resource_url().to_string(),
            ListParams {
                label_selector: labels,
                field_selector: fields,
                ..Default::default()
            },
            kind.resource_key(),
            generation,
            tx,
        )
    }

    /// Open the watch a launch would open, wait for its initial sync, and
    /// report what happened. For `sofka info`, which has no session to count
    /// watches over and so runs one instead.
    ///
    /// Discovery working says nothing about whether watches do: a proxy or
    /// load balancer that closes long-lived connections passes every other
    /// check and still leaves the TUI with an empty, never-syncing table.
    pub async fn probe_watch(
        &self,
        resource: &str,
        namespace: &str,
        timeout: Duration,
    ) -> WatchProbe {
        let Some(kind) = self.resolve(resource) else {
            return WatchProbe::Unresolved;
        };
        let ns = if kind.namespaced { namespace } else { "" };
        let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
        let started = std::time::Instant::now();
        let (headers_tx, mut headers_rx) = tokio::sync::watch::channel(false);
        let client = self.client.clone();
        let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let client = client.clone();
            let headers_tx = headers_tx.clone();
            async move {
                // A list clears evidence from an earlier streaming-list attempt.
                headers_tx.send_replace(false);
                let watch = request.uri().query().is_some_and(|q| {
                    form_urlencoded::parse(q.as_bytes())
                        .any(|(key, value)| key == "watch" && value == "true")
                });
                let response = client.send(request).await?;
                if watch && response.status().is_success() {
                    headers_tx.send_replace(true);
                }
                Ok::<_, kube::Error>(response)
            }
        });
        let client = Client::new(service, self.default_namespace.clone());
        let task = spawn_watch_task(
            kind.api(client, ns),
            kind.ar.group.clone(),
            kind.ar.plural.clone(),
            ns.to_string(),
            watcher::Config::default().any_semantic(),
            Arc::clone(&self.streaming_lists),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Notify::new()),
            1,
            tx,
        );

        let mut probe = WatchProbe::Ran {
            synced: None,
            objects: 0,
            polling: false,
            errors: 0,
            last_error: None,
        };
        let WatchProbe::Ran {
            synced,
            objects,
            polling,
            errors,
            last_error,
        } = &mut probe
        else {
            unreachable!("just constructed")
        };
        let deadline = tokio::time::Instant::now() + timeout;
        // A polled view has no watch whose headers could arrive.
        while synced.is_none() || !(*polling || *headers_rx.borrow()) {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                changed = headers_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                msg = rx.recv() => match msg {
                    Some(Msg::Applied { .. }) => *objects += 1,
                    Some(Msg::Synced { .. }) => *synced = Some(started.elapsed()),
                    // The poll sends its whole first list after this, which
                    // replaces whatever the refused watch's list counted.
                    Some(Msg::WatchPolling { .. }) => {
                        *polling = true;
                        *objects = 0;
                        *synced = None;
                    }
                    Some(Msg::Reset { .. }) => {
                        *objects = 0;
                        *synced = None;
                    }
                    Some(Msg::WatchError { error, .. }) => {
                        *errors += 1;
                        *last_error = Some(error);
                        break;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }
        if synced.is_some() && (*polling || *headers_rx.borrow()) && *errors == 0 {
            *synced = Some(started.elapsed());
        } else {
            *synced = None;
        }
        task.abort();
        let _ = task.await;
        probe
    }

    /// List namespaces for the namespace switcher.
    pub async fn namespaces(&self) -> Result<Vec<String>> {
        if let Some(kind) = self.resolve("namespaces") {
            let api: Api<DynamicObject> = Api::all_with(self.client.clone(), &kind.ar);
            let list = api.list(&ListParams::default()).await?;
            let mut names: Vec<String> = list
                .items
                .into_iter()
                .filter_map(|o| o.metadata.name)
                .collect();
            names.sort();
            Ok(names)
        } else {
            Ok(vec![])
        }
    }
}

/// One API discovery run, applied to a cluster with [`Cluster::apply_discovery`].
pub struct Discovery(discovery::Discovered);

/// Run API discovery again, off the UI thread, for a connected cluster.
pub async fn rediscover(client: &Client) -> Result<Discovery> {
    Ok(Discovery(discovery::discover(client).await?))
}

/// Every namespaced kind the cluster serves `list` on, from a fresh API
/// discovery, with the API groups discovery had to skip.
pub async fn namespaced_kinds(client: &Client) -> Result<(Vec<Kind>, Vec<String>)> {
    let discovered = discovery::discover(client).await?;
    Ok((discovered.child_kinds, discovered.skipped))
}

fn is_gone_status(status: &kube::core::Status) -> bool {
    status.code == 410 || status.reason == "Expired"
}

/// A watch error the watcher recovers from by itself: the resourceVersion the
/// watch resumed from was already compacted away by etcd (HTTP 410 Gone,
/// reason `Expired` — "too old resource version"). Routine on quiet resources
/// with short compaction windows; the watcher re-lists and carries on.
pub fn watch_error_is_benign(e: &watcher::Error) -> bool {
    match e {
        watcher::Error::WatchError(status) => is_gone_status(status),
        watcher::Error::WatchStartFailed(kube::Error::Api(status))
        | watcher::Error::WatchFailed(kube::Error::Api(status)) => is_gone_status(status),
        _ => false,
    }
}

/// kube-runtime leaves `State::InitListed { resource_version }` intact when an
/// HTTP 410 arrives during watch start/read rather than as an inline
/// `WatchEvent::Error`, and only resets inline `WatchEvent::Error` on
/// `code == 410`. Rebuild the watch stream whenever a gone/expired error would
/// otherwise reuse the stale resourceVersion.
fn needs_watch_reset(e: &watcher::Error) -> bool {
    match e {
        watcher::Error::WatchStartFailed(kube::Error::Api(status))
        | watcher::Error::WatchFailed(kube::Error::Api(status)) => is_gone_status(status),
        watcher::Error::WatchError(status) => status.code != 410 && is_gone_status(status),
        _ => false,
    }
}

/// Errors that specifically mean the API server rejected streaming-list
/// watch parameters. Authentication, throttling, transport, and server errors
/// remain visible to the user instead of being disguised by a fallback. The
/// one server error accepted is the apiserver's refusal to stream from a store
/// without watch progress support, such as kine in KubeSolo.
fn streaming_lists_unsupported(e: &watcher::Error) -> bool {
    let unsupported_status = |status: &kube::core::Status| {
        matches!(status.code, 400 | 404 | 405 | 422)
            || (status.code == 500 && status.message.contains("RequestWatchProgress"))
    };
    match e {
        watcher::Error::WatchStartFailed(kube::Error::Api(status)) => unsupported_status(status),
        watcher::Error::WatchFailed(kube::Error::Api(status)) => unsupported_status(status),
        watcher::Error::WatchError(status) => unsupported_status(status),
        _ => false,
    }
}

/// How often a view lists its objects when RBAC refuses its watch.
pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// RBAC refused the watch request itself: the streaming list, or the watch
/// after a plain list. A refused list is a different failure and stays one.
fn watch_forbidden(e: &watcher::Error) -> bool {
    match e {
        watcher::Error::WatchStartFailed(kube::Error::Api(status))
        | watcher::Error::WatchFailed(kube::Error::Api(status)) => status.is_forbidden(),
        watcher::Error::WatchError(status) => status.is_forbidden(),
        _ => false,
    }
}

async fn list_objects(
    api: &Api<DynamicObject>,
    params: &ListParams,
) -> kube::Result<Vec<DynamicObject>> {
    let mut list = api.list(params).await?;
    for obj in &mut list.items {
        obj.managed_fields_mut().clear();
    }
    Ok(list.items)
}

/// Keep a view current with a list every [`POLL_INTERVAL`] after RBAC refused
/// its watch. Each list is diffed against the previous one by resourceVersion,
/// so the store gets the adds, changes, and deletes a re-list would give it
/// without re-applying the rows that did not change. `relist` resets the store
/// first when an earlier list already filled it.
async fn poll_lists(
    api: Api<DynamicObject>,
    params: ListParams,
    kind: String,
    mut objects: Vec<DynamicObject>,
    relist: bool,
    generation: u64,
    tx: Sender<Msg>,
) {
    crate::log_warn!(
        "watch.polling",
        kind = kind,
        interval_secs = POLL_INTERVAL.as_secs(),
        generation = generation
    );
    if tx.send(Msg::WatchPolling { generation }).await.is_err()
        || (relist && tx.send(Msg::Reset { generation }).await.is_err())
    {
        return;
    }
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    let mut synced = false;
    let mut backoff = watcher::DefaultBackoff::default();
    let mut failed = false;
    loop {
        let mut current = HashMap::with_capacity(objects.len());
        for obj in objects {
            let key = row_key(&obj);
            let version = obj
                .metadata
                .resource_version
                .clone()
                .filter(|v| !v.is_empty());
            // Virtual/metrics objects often carry no `resourceVersion`; always
            // re-apply them instead of treating `None == None` as unchanged.
            let changed = match (seen.remove(&key), &version) {
                (Some(Some(old)), Some(new)) => old != *new,
                _ => true,
            };
            current.insert(key.clone(), version);
            if changed
                && tx
                    .send(Msg::Applied {
                        generation,
                        key,
                        obj: Box::new(obj),
                    })
                    .await
                    .is_err()
            {
                return;
            }
        }
        for key in std::mem::replace(&mut seen, current).into_keys() {
            if tx.send(Msg::Deleted { generation, key }).await.is_err() {
                return;
            }
        }
        if !synced {
            synced = true;
            if tx.send(Msg::Synced { generation }).await.is_err() {
                return;
            }
        }
        let mut delay = POLL_INTERVAL;
        objects = loop {
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = tx.closed() => return,
            }
            match list_objects(&api, &params).await {
                Ok(objects) => {
                    backoff.reset();
                    if std::mem::take(&mut failed)
                        && tx.send(Msg::WatchRecovered { generation }).await.is_err()
                    {
                        return;
                    }
                    break objects;
                }
                Err(e) => {
                    let e = watcher::Error::InitialListFailed(e);
                    crate::log_warn!("watch.poll.error", kind = kind, error = e);
                    failed = true;
                    delay = backoff
                        .next()
                        .unwrap_or(Duration::from_secs(30))
                        .max(POLL_INTERVAL);
                    let msg = Msg::WatchError {
                        generation,
                        error: e.to_string(),
                        failure: watch_failure(&e),
                    };
                    if tx.send(msg).await.is_err() {
                        return;
                    }
                }
            }
        };
    }
}

const MAX_WATCH_INSPECT_BYTES: usize = 64 * 1024;
const GONE_BACKOFF_MIN: Duration = Duration::from_millis(200);
const GONE_BACKOFF_MAX: Duration = Duration::from_secs(30);
const GONE_BACKOFF_RESET: Duration = Duration::from_secs(60);

#[derive(serde::Deserialize)]
struct WatchEventHeader {
    #[serde(rename = "type")]
    event_type: Option<String>,
}

/// Inspects only the first newline-delimited JSON event read from a resumed
/// watch stream so `WatchRecovered` is emitted only after an actual non-`ERROR`
/// Kubernetes watch event (including `BOOKMARK`) succeeds on the body, never
/// prematurely on HTTP 200 headers alone.
struct WatchStatusBody {
    inner: kube::client::Body,
    failed: Arc<AtomicBool>,
    recovered_flag: Arc<AtomicBool>,
    recovered_notify: Arc<Notify>,
    line_buf: Vec<u8>,
    inspected: bool,
}

impl WatchStatusBody {
    fn inspect_chunk(&mut self, data: &[u8]) {
        if self.inspected {
            return;
        }
        if let Some(nl) = memchr::memchr(b'\n', data) {
            let line = if self.line_buf.is_empty() {
                &data[..nl]
            } else {
                let take = nl.min(MAX_WATCH_INSPECT_BYTES.saturating_sub(self.line_buf.len()));
                self.line_buf.extend_from_slice(&data[..take]);
                &self.line_buf
            };
            let valid_event = serde_json::from_slice::<WatchEventHeader>(line)
                .ok()
                .and_then(|h| h.event_type)
                .is_some_and(|t| {
                    matches!(t.as_str(), "ADDED" | "MODIFIED" | "DELETED" | "BOOKMARK")
                });
            if valid_event && self.failed.swap(false, Ordering::AcqRel) {
                self.recovered_flag.store(true, Ordering::Release);
                self.recovered_notify.notify_one();
            }
            self.line_buf.clear();
            self.line_buf.shrink_to_fit();
            self.inspected = true;
        } else if self.line_buf.len() + data.len() <= MAX_WATCH_INSPECT_BYTES {
            self.line_buf.extend_from_slice(data);
        } else {
            // Valid >64 KiB ADDED/MODIFIED/DELETED events still emit
            // WatchRecovered via `Event::Apply`/`Event::Delete` in
            // `spawn_watch_task`; stop buffering without guessing from raw
            // bytes so large non-JSON error pages cannot trigger false recovery.
            self.line_buf.clear();
            self.line_buf.shrink_to_fit();
            self.inspected = true;
        }
    }
}

impl hyper::body::Body for WatchStatusBody {
    type Data = hyper::body::Bytes;
    type Error = kube::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<std::result::Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let poll = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(ref frame))) = poll
            && let Some(data) = frame.data_ref()
        {
            self.inspect_chunk(data);
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

fn watch_status_client(
    client: Client,
    failed: Arc<AtomicBool>,
    recovered_flag: Arc<AtomicBool>,
    recovered_notify: Arc<Notify>,
) -> Client {
    let namespace = client.default_namespace().to_string();
    let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
        let client = client.clone();
        let failed = Arc::clone(&failed);
        let recovered_flag = Arc::clone(&recovered_flag);
        let recovered_notify = Arc::clone(&recovered_notify);
        async move {
            let query = request.uri().query().unwrap_or_default();
            let params: HashMap<_, _> = form_urlencoded::parse(query.as_bytes()).collect();
            let resumed = params.get("watch").is_some_and(|v| v == "true")
                && !params.get("sendInitialEvents").is_some_and(|v| v == "true");
            let response = client.send(request).await?;
            let inspect = resumed && response.status().is_success();
            let (parts, body) = response.into_parts();
            let wrapped = WatchStatusBody {
                inner: body,
                failed,
                recovered_flag,
                recovered_notify,
                line_buf: Vec::new(),
                inspected: !inspect,
            };
            Ok::<_, kube::Error>(http::Response::from_parts(parts, wrapped))
        }
    });
    Client::new(service, namespace)
}

#[allow(clippy::too_many_arguments)]
fn spawn_watch_task(
    api: Api<DynamicObject>,
    group: String,
    kind: String,
    ns: String,
    cfg: watcher::Config,
    streaming_lists: Arc<StreamingLists>,
    watch_failed: Arc<AtomicBool>,
    recovered_flag: Arc<AtomicBool>,
    recovered_notify: Arc<Notify>,
    generation: u64,
    tx: Sender<Msg>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut using_streaming = streaming_lists.get(&group) != STREAMING_UNSUPPORTED;
        let mut initializing = true;
        // Distinct from `initializing`, which drives the streaming-list
        // fallback and must keep its current lifetime: this tracks whether a
        // list is in flight, so an Init after the first list logs a re-list.
        // Starts true because the Reset below opens the first list.
        let mut listing = true;
        let list_params = ListParams {
            label_selector: cfg.label_selector.clone(),
            field_selector: cfg.field_selector.clone(),
            ..Default::default()
        }
        .at("0");
        let mut polled = None;
        let build_stream = |using_streaming: bool| {
            watcher(
                api.clone(),
                if using_streaming {
                    cfg.clone().streaming_lists()
                } else {
                    cfg.clone()
                },
            )
            .modify(|obj| obj.managed_fields_mut().clear())
            .boxed()
        };
        let mut stream = build_stream(using_streaming);
        crate::log_info!(
            "watch.start",
            kind = kind,
            ns = if ns.is_empty() { "*" } else { ns.as_str() },
            generation = generation
        );
        if tx.send(Msg::Reset { generation }).await.is_err() {
            return;
        }

        let mut backoff = watcher::DefaultBackoff::default();
        let mut gone_delay = Duration::ZERO;
        let mut last_gone: Option<Instant> = None;
        loop {
            let Some(event) = (loop {
                if recovered_flag.swap(false, Ordering::AcqRel)
                    && tx.send(Msg::WatchRecovered { generation }).await.is_err()
                {
                    return;
                }
                tokio::select! {
                    biased;
                    _ = recovered_notify.notified() => continue,
                    event = stream.next() => break event,
                }
            }) else {
                break;
            };
            if recovered_flag.swap(false, Ordering::AcqRel)
                && tx.send(Msg::WatchRecovered { generation }).await.is_err()
            {
                break;
            }
            if using_streaming
                && initializing
                && event.as_ref().is_err_and(streaming_lists_unsupported)
            {
                streaming_lists.mark_unsupported(&group);
                using_streaming = false;
                stream = build_stream(false);
                continue;
            }
            // kube's watcher would only retry the refused watch, so a list
            // that RBAC allows takes over as a poll. If the list is refused
            // too, the watch error below is reported as before.
            if let Err(e) = &event
                && watch_forbidden(e)
            {
                match list_objects(&api, &list_params).await {
                    Ok(objects) => {
                        polled = Some(objects);
                        break;
                    }
                    Err(error) => {
                        crate::log_debug!("watch.poll.refused", kind = kind, error = error);
                    }
                }
            }
            // Initialisation events can repeat before each failed list request.
            // Reset the error backoff after progress; only reset 410 backoff
            // once real post-list watch events arrive so a tight 410 loop
            // cannot spin between InitDone and Gone.
            if matches!(
                event,
                Ok(watcher::Event::Apply(_) | watcher::Event::Delete(_))
            ) {
                backoff.reset();
                gone_delay = Duration::ZERO;
                last_gone = None;
            } else if matches!(event, Ok(watcher::Event::InitDone)) {
                backoff.reset();
            }
            if (matches!(
                event,
                Ok(watcher::Event::Apply(_) | watcher::Event::Delete(_))
            ) || (using_streaming && matches!(event, Ok(watcher::Event::InitDone))))
                && watch_failed.swap(false, Ordering::AcqRel)
            {
                recovered_flag.store(false, Ordering::Release);
                if tx.send(Msg::WatchRecovered { generation }).await.is_err() {
                    break;
                }
            }
            let mut retry_delay = None;
            let msg = match event {
                Ok(watcher::Event::Apply(obj)) | Ok(watcher::Event::InitApply(obj)) => {
                    Msg::Applied {
                        generation,
                        key: row_key(&obj),
                        obj: Box::new(obj),
                    }
                }
                Ok(watcher::Event::Delete(obj)) => Msg::Deleted {
                    generation,
                    key: row_key(&obj),
                },
                Ok(watcher::Event::Init) => {
                    if !listing {
                        // The watcher healed a desync by re-listing. The
                        // UI counts this as a reconnect off the same
                        // message, so nothing extra crosses the channel.
                        crate::log_info!("watch.relist", kind = kind, generation = generation);
                    }
                    listing = true;
                    Msg::Reset { generation }
                }
                Ok(watcher::Event::InitDone) => {
                    initializing = false;
                    listing = false;
                    if using_streaming {
                        streaming_lists.mark_supported_if_unknown(&group);
                    }
                    Msg::Synced { generation }
                }
                // The watcher heals a desync by re-listing (or we rebuild the
                // stream when HTTP 410 arrived on WatchStartFailed/WatchFailed
                // where kube-runtime keeps the expired resourceVersion). Apply
                // bounded exponential backoff so broken servers returning
                // immediate 410s cannot spin in a tight loop.
                Err(e) if watch_error_is_benign(&e) => {
                    crate::log_debug!("watch.desync", kind = kind, error = e);
                    if needs_watch_reset(&e) {
                        stream = build_stream(using_streaming);
                    }
                    if last_gone.is_some_and(|t| t.elapsed() >= GONE_BACKOFF_RESET) {
                        gone_delay = Duration::ZERO;
                    }
                    gone_delay = if gone_delay.is_zero() {
                        GONE_BACKOFF_MIN
                    } else {
                        (gone_delay * 2).min(GONE_BACKOFF_MAX)
                    };
                    last_gone = Some(Instant::now());
                    tokio::select! {
                        _ = tokio::time::sleep(gone_delay) => {}
                        _ = tx.closed() => break,
                    }
                    continue;
                }
                Err(e) => {
                    crate::log_warn!("watch.error", kind = kind, error = e);
                    watch_failed.store(true, Ordering::Release);
                    recovered_flag.store(false, Ordering::Release);
                    retry_delay = Some(backoff.next().unwrap_or(Duration::from_secs(30)));
                    Msg::WatchError {
                        generation,
                        error: e.to_string(),
                        failure: watch_failure(&e),
                    }
                }
            };
            if tx.send(msg).await.is_err() {
                break; // UI gone
            }
            if let Some(delay) = retry_delay {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = tx.closed() => break,
                }
            }
        }
        if let Some(objects) = polled {
            drop(stream);
            poll_lists(api, list_params, kind, objects, !listing, generation, tx).await;
        }
    })
}

/// Higher wins when two API groups expose the same bare plural/kind (e.g.
/// core `pods` should beat `pods.metrics.k8s.io`, and built-in Kubernetes API
/// groups should beat third-party CRDs).
fn group_priority(group: &str) -> u8 {
    match group {
        "" => 100, // core/v1
        "apps" => 90,
        "batch" => 85,
        "networking.k8s.io" => 80,
        "rbac.authorization.k8s.io" | "storage.k8s.io" | "policy" | "autoscaling" => 75,
        "metrics.k8s.io" | "custom.metrics.k8s.io" | "external.metrics.k8s.io" => 0,
        "extensions" => 65,
        g if g.ends_with(".k8s.io") => 70,
        _ => 50,
    }
}

/// A requested kubeconfig context (or the current one when none was requested),
/// its cluster name, and API-server URL, read offline. For `sofka info` when no
/// live connection is available. The server URL never carries credentials.
pub fn context_info(requested: Option<&str>) -> Option<(String, String, String)> {
    let kubeconfig = kube::config::Kubeconfig::read().ok();
    context_info_from(kubeconfig.as_ref(), requested)
}

fn context_info_from(
    kubeconfig: Option<&kube::config::Kubeconfig>,
    requested: Option<&str>,
) -> Option<(String, String, String)> {
    let context = requested
        .map(str::to_owned)
        .or_else(|| kubeconfig.and_then(|config| config.current_context.clone()))?;
    let cluster_name = kubeconfig
        .and_then(|config| config.contexts.iter().find(|c| c.name == context))
        .and_then(|c| c.context.as_ref())
        .map(|c| c.cluster.clone())
        .unwrap_or_default();
    let server = kubeconfig
        .and_then(|config| config.clusters.iter().find(|c| c.name == cluster_name))
        .and_then(|c| c.cluster.as_ref())
        .and_then(|c| c.server.clone())
        .unwrap_or_default();
    Some((context, cluster_name, server))
}

/// The namespace a kubeconfig context pins, if any. For the offline
/// diagnostics report, which has no live client to ask.
pub fn context_namespace(context: &str) -> Option<String> {
    let kubeconfig = kube::config::Kubeconfig::read().ok()?;
    context_namespace_from(&kubeconfig, Some(context))
}

fn context_namespace_from(kubeconfig: &Kubeconfig, context: Option<&str>) -> Option<String> {
    let context = context.filter(|name| !name.is_empty())?;
    kubeconfig
        .contexts
        .iter()
        .find(|c| c.name == context)?
        .context
        .as_ref()?
        .namespace
        .clone()
        .filter(|ns| !ns.is_empty())
}

/// Public wrapper over [`cluster_name_for`] for resolving per-context config
/// (fleet dashboard read-only policy) without a live connection.
pub fn cluster_name_for_context(context: &str) -> String {
    cluster_name_for(context).unwrap_or_default()
}

/// Kubeconfig cluster name a context points at, when the kubeconfig knows it.
fn cluster_name_for(context: &str) -> Option<String> {
    let kubeconfig = kube::config::Kubeconfig::read().ok()?;
    kubeconfig
        .contexts
        .iter()
        .find(|c| c.name == context)?
        .context
        .as_ref()
        .map(|c| c.cluster.clone())
}

/// Built-in short aliases -> canonical plural. Mirrors common k9s/kubectl ones.
pub const ALIASES: &[(&str, &str)] = &[
    ("po", "pods"),
    ("pod", "pods"),
    ("dp", "deployments"),
    ("deploy", "deployments"),
    ("svc", "services"),
    ("ns", "namespaces"),
    ("no", "nodes"),
    ("node", "nodes"),
    ("cm", "configmaps"),
    ("sec", "secrets"),
    ("secret", "secrets"),
    ("sts", "statefulsets"),
    ("ds", "daemonsets"),
    ("rs", "replicasets"),
    ("rc", "replicationcontrollers"),
    ("ing", "ingresses"),
    ("pv", "persistentvolumes"),
    ("pvc", "persistentvolumeclaims"),
    ("sa", "serviceaccounts"),
    ("jo", "jobs"),
    ("cj", "cronjobs"),
    ("ep", "endpoints"),
    ("ev", "events"),
    ("hpa", "horizontalpodautoscalers"),
    ("pc", "priorityclasses"),
    ("crd", "customresourcedefinitions"),
    ("cr", "clusterroles"),
    ("crb", "clusterrolebindings"),
    ("ro", "roles"),
    ("rb", "rolebindings"),
    ("np", "networkpolicies"),
    ("pdb", "poddisruptionbudgets"),
    ("sc", "storageclasses"),
    // Flux CD — the CRDs' own `shortNames`.
    ("ks", "kustomizations"),
    ("hr", "helmreleases"),
];

#[cfg(any(test, feature = "bench"))]
impl Cluster {
    pub fn fake_with_context(context: &str) -> Self {
        let mut cluster = Self::fake();
        cluster.context = context.into();
        cluster.cli_context = Some(context.into());
        cluster
    }

    /// Keep `config` for credential renewal, as a connect does when the
    /// client holds an exec-issued certificate.
    pub fn keep_credential_source(&mut self, config: Config, certificate: &[u8]) {
        self.credential_source = Some(config);
        self.exec_certificate = Some(certificate.to_vec());
    }

    /// A connectionless cluster for unit tests: the client points at a dummy
    /// URL (no I/O happens until a request is actually made) and the registry
    /// is a small hand-built set of common kinds.
    ///
    /// Also compiled under the `bench` feature, because `benches/` links the
    /// library without `cfg(test)` and needs the same offline fixture.
    pub fn fake() -> Self {
        let config = Config::new("https://127.0.0.1:6443".parse().unwrap());
        let client = Client::try_from(config).expect("build test client");
        let mut cluster = Self {
            client,
            context: "test".into(),
            context_namespace: None,
            cluster_name: "test-cluster".into(),
            cluster_url: "https://127.0.0.1:6443".into(),
            server_version: String::new(),
            default_namespace: "default".into(),
            cli_context: Some("test".into()),
            connected: true,
            allow_v1_client_cert: false,
            no_tls_resumption: false,
            registry: HashMap::new(),
            user_alias_backups: HashMap::new(),
            catalog: Vec::new(),
            discovered: Vec::new(),
            streaming_lists: Arc::new(StreamingLists::default()),
            child_kinds: Vec::new(),
            discovery_warnings: Vec::new(),
            discovery_fallback: None,
            credential_source: None,
            exec_certificate: None,
        };
        cluster.register_kind("", "Pod", "pods", true);
        cluster.register_kind("apps", "Deployment", "deployments", true);
        cluster.register_kind("", "Service", "services", true);
        cluster.register_kind("", "Secret", "secrets", true);
        cluster.register_kind("", "Node", "nodes", false);
        cluster.register_kind("", "Namespace", "namespaces", false);
        cluster.register_kind(
            "certificates.k8s.io",
            "CertificateSigningRequest",
            "certificatesigningrequests",
            false,
        );
        cluster.register_kind("", "Event", "events", true);
        cluster.register_kind("batch", "Job", "jobs", true);
        cluster.register_kind("batch", "CronJob", "cronjobs", true);
        cluster.register_kind(
            "kustomize.toolkit.fluxcd.io",
            "Kustomization",
            "kustomizations",
            true,
        );
        // An alias/plural pair that collide on fuzzy matching (`hr` is a
        // subsequence of horizontalpodautoscalers), for suggestion-priority
        // tests.
        cluster.register_kind(
            "helm.toolkit.fluxcd.io",
            "HelmRelease",
            "helmreleases",
            true,
        );
        let hr = cluster.registry["helmreleases"].clone();
        cluster.registry.insert("hr".to_string(), hr);
        cluster.register_kind(
            "autoscaling",
            "HorizontalPodAutoscaler",
            "horizontalpodautoscalers",
            true,
        );
        cluster.register_kind(
            "external-secrets.io",
            "ExternalSecret",
            "externalsecrets",
            true,
        );
        // A CR without curated columns, for custom-view tests.
        cluster.register_kind("cert-manager.io", "Certificate", "certificates", true);
        // A CRD whose plural collides with the `:snapshots` built-in command,
        // for palette-priority tests (CRD names outrank built-ins).
        cluster.register_kind("kopiur.home-operations.com", "Snapshot", "snapshots", true);
        // ArgoCD CRDs, for the `t` suspend/resume/sync menu.
        cluster.register_kind("argoproj.io", "Application", "applications", true);
        cluster.register_kind("argoproj.io", "ApplicationSet", "applicationsets", true);
        // A second `events` kind, reachable only by its qualified name — the
        // bare plural stays with core, as `discover` would leave it.
        let events_k8s_io = Kind {
            ar: ApiResource {
                group: "events.k8s.io".to_string(),
                version: "v1".to_string(),
                api_version: "events.k8s.io/v1".to_string(),
                kind: "Event".to_string(),
                plural: "events".to_string(),
            },
            namespaced: true,
            scalable: false,
        };
        cluster
            .registry
            .insert("events.events.k8s.io".to_string(), events_k8s_io.clone());
        cluster.discovered.push(DiscoveredResource {
            kind: events_k8s_io,
            short_names: Vec::new(),
            listable: true,
        });
        cluster
    }

    /// Add one kind to a test cluster, indexed the way [`Cluster::discover`]
    /// indexes a discovered one: by bare plural, lowercased kind, and — for a
    /// grouped kind — `plural.group`, with the plural (and qualified name)
    /// joining the catalog. Lets a test that needs a specific CRD declare it
    /// itself, rather than parking every such kind in [`Cluster::fake`].
    ///
    /// Every kind is registered at version `v1`; the fixture has no need for
    /// anything else.
    pub fn register_kind(&mut self, group: &str, kind: &str, plural: &str, namespaced: bool) {
        self.register_kind_version(group, "v1", kind, plural, namespaced);
    }

    /// [`Self::register_kind`] at a specific API version.
    pub fn register_kind_version(
        &mut self,
        group: &str,
        version: &str,
        kind: &str,
        plural: &str,
        namespaced: bool,
    ) {
        let plural = plural.to_lowercase();
        let k = Kind {
            ar: ApiResource {
                group: group.to_string(),
                version: version.to_string(),
                api_version: if group.is_empty() {
                    version.to_string()
                } else {
                    format!("{group}/{version}")
                },
                kind: kind.to_string(),
                plural: plural.clone(),
            },
            namespaced,
            scalable: group == "apps"
                && matches!(
                    plural.as_str(),
                    "deployments" | "statefulsets" | "replicasets"
                ),
        };
        if namespaced {
            self.child_kinds.push(k.clone());
        }
        self.discovered
            .retain(|r| !(r.kind.ar.group == group && r.kind.ar.kind == kind));
        self.discovered.push(DiscoveredResource {
            kind: k.clone(),
            short_names: Vec::new(),
            listable: true,
        });
        self.user_alias_backups.remove(&kind.to_lowercase());
        self.user_alias_backups.remove(&plural);
        self.registry.insert(kind.to_lowercase(), k.clone());
        self.registry.insert(plural.clone(), k.clone());
        self.catalog.push(plural.clone());
        if !group.is_empty() {
            let qualified = format!("{plural}.{group}");
            self.user_alias_backups.remove(&qualified);
            self.registry.insert(qualified.clone(), k);
            self.catalog.push(qualified);
        }
        self.catalog.sort();
    }

    /// Register a kind the way discovery does, with the CRD's `shortNames`.
    pub fn register_discovered_kind(
        &mut self,
        group: &str,
        version: &str,
        kind: &str,
        plural: &str,
        short_names: &[&str],
    ) {
        self.register_kind_version(group, version, kind, plural, true);
        let mut discovery = self.fake_discovery();
        for resource in &mut discovery.0.resources {
            if resource.kind.ar.group == group && resource.kind.ar.kind == kind {
                resource.short_names = short_names.iter().map(|s| s.to_string()).collect();
            }
        }
        self.apply_discovery(discovery);
    }

    /// The discovery a real cluster serving this fixture's kinds would return.
    pub fn fake_discovery(&self) -> Discovery {
        let mut resources: Vec<discovery::Resource> = self
            .discovered
            .iter()
            .map(|r| discovery::Resource {
                kind: r.kind.clone(),
                short_names: r.short_names.clone(),
                listable: r.listable,
            })
            .collect();
        for kind in self.registry.values() {
            if !resources
                .iter()
                .any(|r| r.kind.ar.group == kind.ar.group && r.kind.ar.kind == kind.ar.kind)
            {
                resources.push(discovery::Resource {
                    kind: kind.clone(),
                    short_names: Vec::new(),
                    listable: true,
                });
            }
        }
        Discovery(discovery::Discovered {
            resources,
            child_kinds: self.child_kinds.clone(),
            skipped: self.discovery_warnings.clone(),
            fallback: self.discovery_fallback.clone(),
        })
    }

    /// Drop every index entry for one kind, for a test of a cluster that does
    /// not serve it.
    pub fn unregister_kind(&mut self, group: &str, kind: &str) {
        self.registry
            .retain(|_, k| !(k.ar.group == group && k.ar.kind == kind));
        self.discovered
            .retain(|r| !(r.kind.ar.group == group && r.kind.ar.kind == kind));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    fn status(code: u16) -> kube::Error {
        kube::Error::Api(Box::new(kube::core::Status {
            code,
            ..Default::default()
        }))
    }

    fn alert(alert: rustls::AlertDescription) -> std::io::Error {
        std::io::Error::other(rustls::Error::AlertReceived(alert))
    }

    #[test]
    fn credentials_are_refused_by_unauthorized_and_certificate_alerts() {
        use super::{credentials_refused, watcher};
        use rustls::AlertDescription as Alert;
        let refused = |error: &(dyn std::error::Error + 'static)| credentials_refused(error);
        assert!(refused(&watcher::Error::WatchStartFailed(status(401))));
        assert!(refused(&watcher::Error::WatchError(Box::new(
            kube::core::Status {
                code: 401,
                ..Default::default()
            }
        ))));
        assert!(!refused(&watcher::Error::WatchStartFailed(status(403))));
        for certificate in [
            Alert::BadCertificate,
            Alert::CertificateExpired,
            Alert::CertificateRevoked,
            Alert::CertificateUnknown,
        ] {
            assert!(refused(&alert(certificate)), "{certificate:?}");
        }
        assert!(!refused(&alert(Alert::HandshakeFailure)));
        assert!(!refused(&std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused
        )));
        let wrapped = kube::Error::Service(Box::new(alert(Alert::CertificateExpired)));
        assert!(refused(&watcher::Error::WatchFailed(wrapped)));
    }

    #[test]
    fn watch_failures_tell_refusals_outages_and_api_errors_apart() {
        use super::{WatchFailure, watch_failure, watcher};
        use rustls::AlertDescription as Alert;
        let service = |error: std::io::Error| kube::Error::Service(Box::new(error));
        assert_eq!(
            watch_failure(&watcher::Error::WatchStartFailed(status(401))),
            WatchFailure::CredentialsRefused
        );
        assert_eq!(
            watch_failure(&watcher::Error::WatchFailed(service(alert(
                Alert::CertificateRevoked
            )))),
            WatchFailure::CredentialsRefused
        );
        assert_eq!(
            watch_failure(&watcher::Error::WatchStartFailed(status(403))),
            WatchFailure::Response
        );
        assert_eq!(
            watch_failure(&watcher::Error::WatchError(Box::default())),
            WatchFailure::Response
        );
        assert_eq!(
            watch_failure(&watcher::Error::WatchStartFailed(service(
                std::io::Error::from(std::io::ErrorKind::ConnectionReset)
            ))),
            WatchFailure::NoResponse
        );
    }

    #[test]
    fn missing_current_context_has_selection_instructions() {
        for current_context in [None, Some(String::new())] {
            let config = kube::config::Kubeconfig {
                current_context,
                ..Default::default()
            };
            let error = super::kubeconfig::infer_with(
                || Ok::<_, anyhow::Error>(config),
                || Err::<kube::Config, _>(anyhow::anyhow!("in-cluster credentials unavailable")),
            )
            .err()
            .unwrap();
            assert!(error.is::<super::MissingCurrentContext>());
            let message = error.to_string();
            assert!(message.starts_with("no current-context in "));
            assert!(message.contains("--context <name>"));
            assert!(message.contains("sofka ctx"));
        }
    }

    #[test]
    fn missing_current_context_keeps_successful_incluster_config() {
        for current_context in [None, Some(String::new())] {
            let kubeconfig = kube::config::Kubeconfig {
                current_context,
                contexts: serde_json::from_value(serde_json::json!([{
                    "name": "default",
                    "context": {"cluster": "unrelated", "namespace": "unrelated-namespace"}
                }]))
                .unwrap(),
                ..Default::default()
            };
            assert_eq!(
                super::context_namespace_from(&kubeconfig, kubeconfig.current_context.as_deref()),
                None
            );
            assert_eq!(
                super::context_namespace_from(&kubeconfig, Some("default")).as_deref(),
                Some("unrelated-namespace")
            );
            let mut inferred = kube::Config::new("https://127.0.0.1:6443".parse().unwrap());
            inferred.default_namespace = "service-account-namespace".into();
            inferred.auth_info.token_file = Some("/service-account/token".into());
            let loaded = super::kubeconfig::infer_with(
                || Ok::<_, anyhow::Error>(kubeconfig),
                || Ok::<_, anyhow::Error>(inferred),
            )
            .unwrap();
            assert_eq!(loaded.config.default_namespace, "service-account-namespace");
            assert_eq!(
                loaded.config.auth_info.token_file.as_deref(),
                Some("/service-account/token")
            );
            assert_eq!(loaded.cli_context, None);
            assert_eq!(loaded.context_namespace, None);
            assert!(loaded.cluster_name.is_empty());
        }
    }

    #[test]
    fn startup_preserves_other_inference_errors() {
        let configured = kube::config::Kubeconfig {
            current_context: Some("prod".into()),
            ..Default::default()
        };
        let err = super::kubeconfig::infer_with(
            || Err::<kube::config::Kubeconfig, _>(anyhow::anyhow!("invalid certificate data")),
            || Err::<kube::Config, _>(anyhow::anyhow!("not in cluster")),
        )
        .err()
        .unwrap();
        assert!(!err.is::<super::MissingCurrentContext>());
        assert!(err.to_string().starts_with("loading kubeconfig"));
        assert_eq!(err.root_cause().to_string(), "invalid certificate data");

        let err = super::kubeconfig::infer_with(
            || Ok::<_, anyhow::Error>(configured),
            || Err::<kube::Config, _>(anyhow::anyhow!("not in cluster")),
        )
        .err()
        .unwrap();
        assert!(!err.is::<super::MissingCurrentContext>());
        assert!(err.to_string().starts_with("loading kubeconfig"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_auth_failure_is_captured_for_all_interactive_modes() {
        for mode in [None, Some("IfAvailable"), Some("Always"), Some("Never")] {
            let mut config = kube::Config::new("https://127.0.0.1:1".parse().unwrap());
            config.auth_info.exec = Some(
                serde_json::from_value(serde_json::json!({
                    "command": "sh",
                    "args": ["-c", "case \"$KUBERNETES_EXEC_INFO\" in *'\"interactive\":false'*) echo 'SSO session expired' >&2 ;; *) echo 'unexpected interactive mode' >&2 ;; esac; exit 1"],
                    "interactiveMode": mode
                }))
                .unwrap(),
            );
            let error = super::build_client(config, false, false)
                .await
                .err()
                .unwrap();
            assert_eq!(
                error.to_string(),
                "Authentication failed. Run 'aws sso login' for the active AWS profile, then retry.",
                "mode: {mode:?}"
            );
        }
    }

    #[cfg(unix)]
    fn exec_run_failure(stderr: &str) -> kube::runtime::watcher::Error {
        use std::os::unix::process::ExitStatusExt;

        kube::runtime::watcher::Error::WatchStartFailed(kube::Error::Auth(
            kube::client::AuthError::AuthExecRun {
                cmd: "aws".into(),
                out: Box::new(std::process::Output {
                    status: std::process::ExitStatus::from_raw(256),
                    stdout: vec![],
                    stderr: stderr.as_bytes().to_vec(),
                }),
            },
        ))
    }

    fn exec_auth_message(error: &(dyn std::error::Error + 'static)) -> Option<String> {
        super::exec_auth_failure(error, "aws eks get-token --profile 'mfa role'").map(|failure| {
            match failure {
                super::ExecAuthFailure::NeedsInput(needs) => needs.to_string(),
                super::ExecAuthFailure::Message(message) => message,
            }
        })
    }

    #[cfg(unix)]
    #[test]
    fn watch_auth_failure_has_a_login_hint() {
        let error = exec_run_failure("Error loading SSO Token: Token has expired");
        assert!(exec_auth_message(&error).unwrap().contains("aws sso login"));
        assert!(exec_auth_message(&std::io::Error::other("connection refused")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn mfa_prompt_failure_names_the_command_to_run() {
        let error = exec_run_failure(
            "Warning: Password input may be echoed.\nEnter MFA code for arn:aws:iam::1:mfa/me: \nEOF when reading a line",
        );
        assert_eq!(
            exec_auth_message(&error).unwrap(),
            "MFA code required. Run this in a shell, enter the code, then retry: aws eks get-token --profile 'mfa role'"
        );
        let error = exec_run_failure("sh: /dev/tty: Device not configured");
        assert_eq!(
            exec_auth_message(&error).unwrap(),
            "Authentication command needs terminal input. Run this in a shell, then retry: aws eks get-token --profile 'mfa role'"
        );
    }

    #[cfg(unix)]
    #[test]
    fn needs_input_survives_the_io_error_the_client_layer_wraps_it_in() {
        let needs = super::ExecNeedsInput {
            command: "aws eks get-token".into(),
            mfa: true,
        };
        let wrapped = kube::Error::Service(std::io::Error::other(needs.clone()).into());
        assert_eq!(super::exec_needs_input(&wrapped), Some(&needs));
        let error = anyhow::Error::new(needs.clone()).context("connecting");
        assert_eq!(super::exec_needs_input(error.as_ref()), Some(&needs));
        assert!(super::exec_needs_input(&std::io::Error::other("refused")).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_interactive_run_tells_the_plugin_it_may_prompt() {
        let out = std::env::temp_dir().join(format!("sofka-exec-info-{}", std::process::id()));
        let exec = |mode: Option<&str>, status: u8| -> kube::config::ExecConfig {
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1beta1",
                "command": "sh",
                "args": ["-c", format!("printf '%s' \"$KUBERNETES_EXEC_INFO $PROFILE\" > \"$OUT\"; exit {status}")],
                "env": [
                    {"name": "OUT", "value": out.to_str().unwrap()},
                    {"name": "PROFILE", "value": "mfa"}
                ],
                "interactiveMode": mode
            }))
            .unwrap()
        };

        super::run_exec_interactively(&exec(None, 0), std::future::pending())
            .await
            .unwrap();
        let info = std::fs::read_to_string(&out).unwrap();
        assert!(info.contains(r#""interactive":true"#), "{info}");
        assert!(
            info.contains(r#""apiVersion":"client.authentication.k8s.io/v1beta1""#),
            "{info}"
        );
        assert!(info.ends_with(" mfa"), "{info}");

        let error =
            super::run_exec_interactively(&exec(Some("IfAvailable"), 3), std::future::pending())
                .await
                .unwrap_err();
        assert!(error.to_string().starts_with("OUT="), "{error}");
        assert!(error.to_string().contains("exit status: 3"), "{error}");

        std::fs::remove_file(&out).unwrap();
        let error = super::run_exec_interactively(&exec(Some("Never"), 0), std::future::pending())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("interactiveMode: Never"),
            "{error}"
        );
        assert!(!out.exists(), "a Never plugin must not run");
    }

    #[test]
    fn exec_command_line_quotes_only_words_that_need_it() {
        let exec: kube::config::ExecConfig = serde_json::from_value(serde_json::json!({
            "command": "aws",
            "args": ["eks", "get-token", "--cluster-name", "prod", "--profile", "it's mine", ""]
        }))
        .unwrap();
        assert_eq!(
            super::exec_command_line(&exec),
            "aws eks get-token --cluster-name prod --profile 'it'\\''s mine' ''"
        );
    }

    #[test]
    fn exec_command_line_keeps_the_profile_env_and_hides_credentials() {
        let exec: kube::config::ExecConfig = serde_json::from_value(serde_json::json!({
            "command": "kubelogin",
            "args": [
                "get-token", "--client-secret", "s3cr3t", "--password=hunter2",
                "--token", "-dashed", "--server-id", "x", "--login=https://me:pw1@idp"
            ],
            "env": [
                {"name": "AWS_PROFILE", "value": "prod admin"},
                {"name": "AWS_SECRET_ACCESS_KEY", "value": "abc123"},
                {"name": "HTTPS_PROXY", "value": "http://user:pw2@10.0.0.5:3128"},
                {"name": "NOTE", "value": "basic admin"}
            ]
        }))
        .unwrap();
        let line = super::exec_command_line(&exec);
        assert_eq!(
            line,
            "AWS_PROFILE='prod admin' AWS_SECRET_ACCESS_KEY=«redacted» \
             HTTPS_PROXY='http://«redacted»@10.0.0.5:3128' NOTE='basic «redacted»' \
             kubelogin get-token --client-secret «redacted» --password=«redacted» --token «redacted» \
             --server-id x '--login=https://«redacted»@idp'"
        );
        for secret in ["s3cr3t", "hunter2", "abc123", "-dashed", "pw1", "pw2"] {
            assert!(!line.contains(secret), "{line}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn mfa_errors_that_asked_for_nothing_are_not_input_requests() {
        for (stderr, expected_snippet) in [
            (
                "An error occurred (AccessDenied) when calling the AssumeRole operation: MultiFactorAuthentication failed with invalid MFA one time pass code.",
                "AccessDenied",
            ),
            (
                "The mfa_serial in profile prod is not a valid ARN",
                "mfa_serial",
            ),
        ] {
            let failure =
                super::exec_auth_failure(&exec_run_failure(stderr), "aws eks get-token").unwrap();
            let super::ExecAuthFailure::Message(message) = failure else {
                panic!("expected Message, got NeedsInput for {stderr}");
            };
            assert!(
                message.starts_with("Authentication command failed: "),
                "{message}"
            );
            assert!(message.contains(expected_snippet), "{message}");
            assert!(
                message.ends_with("Log in with your credential provider, then retry."),
                "{message}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn exec_auth_failure_matches_sso_on_word_boundaries_and_sanitizes_stderr() {
        // Substrings containing "sso" inside other words must NOT suggest `aws sso login`.
        for non_sso in [
            "No role associated with profile prod",
            "Session dissolved unexpectedly",
            "password rejected for user",
        ] {
            let msg = exec_auth_message(&exec_run_failure(non_sso)).unwrap();
            assert!(!msg.contains("aws sso login"), "{non_sso}: {msg}");
            assert!(
                msg.contains("Log in with your credential provider"),
                "{non_sso}: {msg}"
            );
            assert!(msg.contains(non_sso), "{non_sso}: {msg}");
        }
        // Genuine word-bounded SSO errors still suggest `aws sso login`.
        for sso in [
            "Error loading SSO Token: expired",
            "aws-sso login required",
            "sso: unauthorized",
        ] {
            let msg = exec_auth_message(&exec_run_failure(sso)).unwrap();
            assert!(msg.contains("aws sso login"), "{sso}: {msg}");
        }
        // Control characters and credentials in stderr are sanitized/redacted.
        let leaky = "\x1b[31mLogin failed\x1b[0m: token=super-secret-value\nBearer eyJabcdef";
        let msg = exec_auth_message(&exec_run_failure(leaky)).unwrap();
        assert!(msg.contains("Login failed"), "{msg}");
        assert!(!msg.contains('\x1b'), "{msg}");
        assert!(!msg.contains("super-secret-value"), "{msg}");
        assert!(!msg.contains("eyJabcdef"), "{msg}");
    }

    #[test]
    fn exec_command_line_quotes_non_identifier_env_and_closes_secret_next_bypass() {
        let exec: kube::config::ExecConfig = serde_json::from_value(serde_json::json!({
            "command": "aws",
            "args": [
                "eks", "get-token",
                "--use-token", "--password", "hunter2",
                "--client-secret", "--token=inline-secret",
                "--cluster", "prod"
            ],
            "env": [
                {"name": "AWS_PROFILE", "value": "prod"},
                {"name": "BAD;whoami", "value": "x"},
                {"name": "MY-SECRET-TOKEN", "value": "topsecret"},
                {"name": "DROP=ME", "value": "ignored"},
                {"name": "", "value": "ignored"}
            ]
        }))
        .unwrap();
        let line = super::exec_command_line(&exec);
        assert!(
            line.starts_with(
                "env -- AWS_PROFILE=prod 'BAD;whoami=x' 'MY-SECRET-TOKEN=«redacted»' aws "
            ),
            "{line}"
        );
        for leaked in ["hunter2", "inline-secret", "topsecret", "DROP=ME"] {
            assert!(!line.contains(leaked), "{line}");
        }
        assert!(line.ends_with("--cluster prod"), "{line}");
    }

    #[test]
    fn exec_command_line_places_env_terminator_before_leading_dash_env_name() {
        let exec: kube::config::ExecConfig = serde_json::from_value(serde_json::json!({
            "command": "aws",
            "args": ["eks", "get-token"],
            "env": [
                {"name": "-S echo pwned ", "value": "x"},
                {"name": "AWS_PROFILE", "value": "prod"}
            ]
        }))
        .unwrap();
        let line = super::exec_command_line(&exec);
        assert!(
            line.starts_with("env -- '-S echo pwned =x' AWS_PROFILE=prod aws "),
            "{line}"
        );
        assert!(!line.contains(" -- aws"), "{line}");
    }

    #[tokio::test]
    async fn disconnected_cluster_is_infallible_and_fails_requests_with_not_connected() {
        let cluster = Cluster::disconnected(Some("missing-ctx"));
        assert!(!cluster.connected);
        assert_eq!(cluster.context, "missing-ctx");
        let err = cluster.client.apiserver_version().await.unwrap_err();
        assert!(
            err.to_string().contains("not connected to a cluster"),
            "{err}"
        );
    }

    use super::*;

    fn probe_cluster(streaming: bool, status: u16, delay: Duration) -> Cluster {
        let lists = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut cluster = Cluster::fake();
        cluster.client = Client::new(
            tower::service_fn(move |req: http::Request<kube::client::Body>| {
                let lists = Arc::clone(&lists);
                async move {
                    let query = req.uri().query().unwrap_or("");
                    let watch = query.contains("watch=true");
                    let initial = query.contains("sendInitialEvents=true");
                    let (code, body) = if initial && streaming {
                        (200, concat!(
                    "{\"type\":\"ADDED\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"one\",\"resourceVersion\":\"1\"}}}\n",
                    "{\"type\":\"BOOKMARK\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"resourceVersion\":\"1\",\"annotations\":{\"k8s.io/initial-events-end\":\"true\"}}}}\n"
                ).to_string())
                    } else if initial {
                        (400, r#"{"kind":"Status","apiVersion":"v1","status":"Failure","reason":"BadRequest","message":"streaming lists unsupported","code":400}"#.into())
                    } else if watch {
                        tokio::time::sleep(delay).await;
                        (
                            status,
                            if status == 200 {
                                String::new()
                            } else {
                                serde_json::json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":if status == 403 { "Forbidden" } else { "ServiceUnavailable" },"message":"watch refused","code":status}).to_string()
                            },
                        )
                    } else if lists.fetch_add(1, Ordering::SeqCst) == 0 {
                        (200, r#"{"kind":"PodList","apiVersion":"v1","metadata":{"resourceVersion":"1"},"items":[{"apiVersion":"v1","kind":"Pod","metadata":{"name":"one","resourceVersion":"1"}}]}"#.into())
                    } else {
                        (200, r#"{"kind":"PodList","apiVersion":"v1","metadata":{"resourceVersion":"2"},"items":[{"apiVersion":"v1","kind":"Pod","metadata":{"name":"one","resourceVersion":"1"}},{"apiVersion":"v1","kind":"Pod","metadata":{"name":"two","resourceVersion":"2"}}]}"#.into())
                    };
                    let keep_open = watch && code == 200;
                    let frames = futures_util::stream::iter([Ok::<_, std::io::Error>(
                        hyper::body::Frame::data(hyper::body::Bytes::from(body)),
                    )])
                    .chain(futures_util::stream::poll_fn(move |_| {
                        if keep_open {
                            Poll::Pending
                        } else {
                            Poll::Ready(None)
                        }
                    }));
                    Ok::<_, std::io::Error>(
                        http::Response::builder()
                            .status(code)
                            .body(http_body_util::StreamBody::new(frames))
                            .unwrap(),
                    )
                }
            }),
            "default",
        );
        cluster
    }

    #[tokio::test]
    async fn probe_requires_watch_headers_after_a_successful_list() {
        let cluster = probe_cluster(false, 503, Duration::from_millis(20));
        let probe = cluster
            .probe_watch("pods", "default", Duration::from_secs(1))
            .await;
        assert!(
            matches!(&probe, WatchProbe::Ran { synced: None, objects: 1, polling: false, errors: 1, last_error: Some(error) } if error.contains("watch refused"))
        );
    }

    #[tokio::test]
    async fn probe_reports_polling_when_rbac_forbids_the_watch() {
        // The fallback list has one more pod than the refused watch's list,
        // so a count from the earlier list would show up as 1.
        let cluster = probe_cluster(false, 403, Duration::ZERO);
        let probe = cluster
            .probe_watch("pods", "default", Duration::from_secs(1))
            .await;
        assert!(matches!(
            probe,
            WatchProbe::Ran {
                synced: Some(_),
                objects: 2,
                polling: true,
                errors: 0,
                last_error: None,
            }
        ));
    }

    #[tokio::test]
    async fn probe_bounds_the_wait_for_watch_headers() {
        let cluster = probe_cluster(false, 200, Duration::from_secs(1));
        let probe = cluster
            .probe_watch("pods", "default", Duration::from_millis(30))
            .await;
        assert!(matches!(
            probe,
            WatchProbe::Ran {
                synced: None,
                objects: 1,
                errors: 0,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn probe_accepts_a_quiet_watch_after_the_fallback_list() {
        let cluster = probe_cluster(false, 200, Duration::from_millis(20));
        let probe = cluster
            .probe_watch("pods", "default", Duration::from_secs(1))
            .await;
        assert!(
            matches!(probe, WatchProbe::Ran { synced: Some(elapsed), objects: 1, errors: 0, .. } if elapsed >= Duration::from_millis(20))
        );
    }

    #[tokio::test]
    async fn probe_accepts_a_complete_streaming_list() {
        let cluster = probe_cluster(true, 403, Duration::ZERO);
        let probe = cluster
            .probe_watch("pods", "default", Duration::from_secs(1))
            .await;
        assert!(matches!(
            probe,
            WatchProbe::Ran {
                synced: Some(_),
                objects: 1,
                errors: 0,
                ..
            }
        ));
    }

    fn exec_latency() -> (u64, u64, f64) {
        crate::diagnostics::latency_summary()
            .into_iter()
            .find(|summary| summary.op == Op::Exec)
            .map(|summary| (summary.count, summary.errors, summary.max_ms))
            .unwrap_or_default()
    }

    #[test]
    fn meter_records_completed_and_cancelled_requests_once() {
        let _guard = crate::diagnostics::LATENCY_TEST_LOCK.lock().unwrap();
        let before = exec_latency();
        let waker = futures_util::task::noop_waker_ref();
        let mut cx = TaskContext::from_waker(waker);

        let mut completed = Metered::new(
            std::future::ready(Ok::<_, std::io::Error>(http::Response::new(()))),
            Op::Exec,
        );
        assert!(matches!(
            Pin::new(&mut completed).poll(&mut cx),
            Poll::Ready(Ok(_))
        ));
        drop(completed);
        let after_completed = exec_latency();
        assert_eq!(after_completed.0, before.0 + 1);
        assert_eq!(after_completed.1, before.1);

        let mut cancelled = Metered::new(
            std::future::pending::<Result<http::Response<()>, std::io::Error>>(),
            Op::Exec,
        );
        assert!(Pin::new(&mut cancelled).poll(&mut cx).is_pending());
        std::thread::sleep(Duration::from_millis(2));
        drop(cancelled);
        let after_cancelled = exec_latency();
        assert_eq!(after_cancelled.0, after_completed.0 + 1);
        assert_eq!(after_cancelled.1, after_completed.1 + 1);
        assert!(after_cancelled.2 >= 1.0, "max {}", after_cancelled.2);
    }

    /// A context whose cluster entry is missing, or has no server, cannot
    /// connect and must not be offered as a destination — while every alias
    /// that can connect stays, both by server and by name.
    #[test]
    fn context_index_skips_contexts_without_a_server() {
        let kubeconfig: Kubeconfig = serde_yaml::from_str(
            r#"
contexts:
  - name: eks-prod-general
    context: { cluster: deleted-cluster }
  - name: prod
    context: { cluster: "arn:aws:eks:us-east-1:1:cluster/eks-prod-general" }
  - name: prod-alias
    context: { cluster: "arn:aws:eks:us-east-1:1:cluster/eks-prod-general" }
  - name: empty
    context: { cluster: no-server }
  - name: blank
    context: { cluster: blank-server }
clusters:
  - name: "arn:aws:eks:us-east-1:1:cluster/eks-prod-general"
    cluster: { server: https://prod.example }
  - name: no-server
    cluster: {}
  - name: blank-server
    cluster: { server: "" }
"#,
        )
        .unwrap();
        let index = ContextIndex::from_kubeconfig(&kubeconfig);
        assert_eq!(
            index.clusters,
            vec![
                (
                    "prod".to_string(),
                    "arn:aws:eks:us-east-1:1:cluster/eks-prod-general".to_string()
                ),
                (
                    "prod-alias".to_string(),
                    "arn:aws:eks:us-east-1:1:cluster/eks-prod-general".to_string()
                ),
            ]
        );
        assert_eq!(
            index
                .by_server
                .get("https://prod.example")
                .map(String::as_str),
            Some("prod-alias"),
            "last alias on the server wins the server map"
        );
        assert_eq!(index.by_server.len(), 1);
        assert_eq!(
            index.server_by_context.get("prod").map(String::as_str),
            Some("https://prod.example")
        );
        assert_eq!(
            index
                .server_by_context
                .get("prod-alias")
                .map(String::as_str),
            Some("https://prod.example")
        );
        assert_eq!(index.server_by_context.len(), 2);
    }

    #[test]
    fn offline_context_info_prefers_the_requested_context() {
        let kubeconfig: Kubeconfig = serde_yaml::from_str(
            r#"
current-context: dev
contexts:
  - name: dev
    context: { cluster: dev-cluster }
  - name: prod
    context: { cluster: prod-cluster }
clusters:
  - name: dev-cluster
    cluster: { server: https://dev.example }
  - name: prod-cluster
    cluster: { server: https://prod.example }
"#,
        )
        .unwrap();

        assert_eq!(
            context_info_from(Some(&kubeconfig), Some("prod")),
            Some((
                "prod".into(),
                "prod-cluster".into(),
                "https://prod.example".into()
            ))
        );
        assert_eq!(
            context_info_from(Some(&kubeconfig), None),
            Some((
                "dev".into(),
                "dev-cluster".into(),
                "https://dev.example".into()
            ))
        );
        assert_eq!(
            context_info_from(None, Some("prod")),
            Some(("prod".into(), String::new(), String::new()))
        );
    }

    #[tokio::test]
    async fn client_accepts_socks5_proxy() {
        let mut config = Config::new("https://127.0.0.1:6443".parse().unwrap());
        config.proxy_url = Some("socks5://127.0.0.1:9090".parse().unwrap());

        Client::try_from(config).expect("build client with a SOCKS5 proxy");
    }

    #[tokio::test]
    async fn dynamic_api_scopes_by_namespace() {
        let client = Client::try_from(Config::new("https://127.0.0.1:6443".parse().unwrap()))
            .expect("offline client");
        let pods = ApiResource::erase::<k8s_openapi::api::core::v1::Pod>(&());
        let nodes = ApiResource::erase::<k8s_openapi::api::core::v1::Node>(&());
        for (ar, namespaced, namespace, url) in [
            (&pods, true, "prod", "/api/v1/namespaces/prod/pods"),
            (&pods, true, "", "/api/v1/pods"),
            (&nodes, false, "prod", "/api/v1/nodes"),
            (&nodes, false, "", "/api/v1/nodes"),
        ] {
            let api = dynamic_api(client.clone(), ar, namespaced, namespace);
            assert_eq!(api.resource_url(), url, "{} in {namespace:?}", ar.plural);
        }
        let kind = Kind {
            ar: pods,
            namespaced: true,
            scalable: false,
        };
        assert_eq!(
            kind.api(client, "prod").resource_url(),
            "/api/v1/namespaces/prod/pods"
        );
    }

    #[test]
    fn expired_watch_errors_are_benign() {
        let expired = watcher::Error::WatchError(Box::new(kube::core::Status {
            code: 410,
            reason: "Expired".into(),
            message: "too old resource version: 1 (2)".into(),
            ..Default::default()
        }));
        assert!(watch_error_is_benign(&expired));
        let forbidden = watcher::Error::WatchError(Box::new(kube::core::Status {
            code: 403,
            reason: "Forbidden".into(),
            ..Default::default()
        }));
        assert!(!watch_error_is_benign(&forbidden));
        assert!(!watch_error_is_benign(&watcher::Error::NoResourceVersion));
    }

    #[test]
    fn needs_watch_reset_covers_http_410_and_non_410_inline_expired() {
        let gone_410 = kube::core::Status {
            code: 410,
            reason: "Expired".into(),
            message: "too old resource version".into(),
            ..Default::default()
        };
        let inline_expired_non_410 = kube::core::Status {
            code: 500,
            reason: "Expired".into(),
            message: "too old resource version".into(),
            ..Default::default()
        };
        let forbidden = kube::core::Status {
            code: 403,
            reason: "Forbidden".into(),
            ..Default::default()
        };

        assert!(needs_watch_reset(&watcher::Error::WatchStartFailed(
            kube::Error::Api(Box::new(gone_410.clone()))
        )));
        assert!(needs_watch_reset(&watcher::Error::WatchFailed(
            kube::Error::Api(Box::new(gone_410.clone()))
        )));
        assert!(needs_watch_reset(&watcher::Error::WatchError(Box::new(
            inline_expired_non_410
        ))));
        assert!(!needs_watch_reset(&watcher::Error::WatchError(Box::new(
            gone_410
        ))));
        assert!(!needs_watch_reset(&watcher::Error::WatchError(Box::new(
            forbidden
        ))));
        assert!(!needs_watch_reset(&watcher::Error::NoResourceVersion));
    }

    #[test]
    fn streaming_fallback_only_accepts_capability_errors() {
        let api_error = |code| {
            watcher::Error::WatchStartFailed(kube::Error::Api(Box::new(kube::core::Status {
                code,
                reason: "test".into(),
                ..Default::default()
            })))
        };
        assert!(streaming_lists_unsupported(&api_error(400)));
        assert!(streaming_lists_unsupported(&api_error(422)));
        assert!(!streaming_lists_unsupported(&api_error(401)));
        assert!(!streaming_lists_unsupported(&api_error(403)));
        assert!(!streaming_lists_unsupported(&api_error(429)));
        assert!(!streaming_lists_unsupported(&api_error(500)));
        assert!(!streaming_lists_unsupported(
            &watcher::Error::NoResourceVersion
        ));
        let progress_disabled = watcher::Error::WatchError(Box::new(kube::core::Status {
            code: 500,
            reason: "InternalError".into(),
            message: "a watch stream was requested by the client but the required storage feature RequestWatchProgress is disabled".into(),
            ..Default::default()
        }));
        assert!(streaming_lists_unsupported(&progress_disabled));
    }

    async fn mock_watch_server(
        responses: Vec<(&'static str, String)>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::collections::VecDeque;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock watch server");
        let addr = listener.local_addr().expect("local addr");
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut responses: VecDeque<_> = responses.into();
            while let Some((status, body)) = responses.pop_front() {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let (r, mut w) = sock.split();
                let mut reader = BufReader::new(r);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                    return;
                }
                seen.lock()
                    .unwrap()
                    .push(request_line.split_whitespace().nth(1).unwrap_or("").into());
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).await.unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                w.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn watch_cluster(url: &str) -> Cluster {
        let mut config = Config::new(url.parse().expect("mock URL"));
        config.default_retry = false;
        let mut cluster = Cluster::fake();
        cluster.client = Client::try_from(config).expect("mock client");
        cluster.cluster_url = url.into();
        cluster
    }

    async fn receive_watch_result(mut rx: tokio::sync::mpsc::Receiver<Msg>) -> (usize, bool) {
        let mut applied = 0;
        for _ in 0..8 {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .expect("watch message timeout")
                .expect("watch channel closed");
            match msg {
                Msg::Applied { .. } => applied += 1,
                Msg::Synced { .. } => return (applied, true),
                Msg::WatchError { .. } => return (applied, false),
                _ => {}
            }
        }
        (applied, false)
    }

    #[tokio::test]
    async fn watch_retries_slow_down_after_repeated_auth_errors() {
        for streaming in [true, false] {
            let error = r#"{"kind":"Status","apiVersion":"v1","status":"Failure","reason":"Unauthorized","code":401}"#.to_string();
            let listed = r#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"10"},"items":[]}"#.to_string();
            let bookmark = "{\"type\":\"BOOKMARK\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"resourceVersion\":\"10\",\"annotations\":{\"k8s.io/initial-events-end\":\"true\"}}}}\n".to_string();
            let (url, requests) = mock_watch_server(vec![
                ("401 Unauthorized", error.clone()),
                ("401 Unauthorized", error.clone()),
                ("401 Unauthorized", error),
                ("200 OK", if streaming { bookmark } else { listed }),
            ])
            .await;
            let cluster = watch_cluster(&url);
            if !streaming {
                cluster.streaming_lists.mark_unsupported("");
            }
            let kind = cluster.resolve("pods").unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
            let mut failures = Vec::new();
            loop {
                match tokio::time::timeout(Duration::from_secs(10), rx.recv())
                    .await
                    .unwrap()
                    .unwrap()
                {
                    Msg::WatchError { .. } => failures.push(Instant::now()),
                    Msg::Synced { .. } => break,
                    _ => {}
                }
            }
            task.abort();
            assert_eq!(failures.len(), 3);
            assert!(failures[1].duration_since(failures[0]) >= Duration::from_millis(800));
            assert!(failures[2].duration_since(failures[1]) >= Duration::from_millis(1600));
            assert!(failures[2].elapsed() >= Duration::from_millis(3200));
            assert!(requests.lock().unwrap().len() >= 4);
        }
    }

    #[tokio::test]
    async fn streaming_watch_initializes_from_initial_events() {
        let body = concat!(
            "{\"type\":\"ADDED\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"a\",\"namespace\":\"default\",\"resourceVersion\":\"10\"}}}\n",
            "{\"type\":\"BOOKMARK\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"resourceVersion\":\"10\",\"annotations\":{\"k8s.io/initial-events-end\":\"true\"}}}}\n"
        )
        .to_string();
        let (url, requests) = mock_watch_server(vec![("200 OK", body)]).await;
        let cluster = watch_cluster(&url);
        let kind = cluster.resolve("pods").unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
        assert_eq!(receive_watch_result(rx).await, (1, true));
        task.abort();
        assert_eq!(cluster.streaming_lists.get(""), STREAMING_SUPPORTED);
        assert!(requests.lock().unwrap()[0].contains("sendInitialEvents=true"));
    }

    #[tokio::test]
    async fn streaming_relist_after_expiry_resets_the_store() {
        let pod = |name: &str| {
            format!(
                "{{\"type\":\"ADDED\",\"object\":{{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{{\"name\":\"{name}\",\"namespace\":\"default\",\"resourceVersion\":\"10\"}}}}}}\n"
            )
        };
        let end = "{\"type\":\"BOOKMARK\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"resourceVersion\":\"10\",\"annotations\":{\"k8s.io/initial-events-end\":\"true\"}}}}\n";
        let expired = "{\"type\":\"ERROR\",\"object\":{\"kind\":\"Status\",\"apiVersion\":\"v1\",\"status\":\"Failure\",\"message\":\"too old resource version\",\"reason\":\"Expired\",\"code\":410}}\n";
        let (url, _) = mock_watch_server(vec![
            ("200 OK", format!("{}{}{end}{expired}", pod("a"), pod("b"))),
            ("200 OK", format!("{}{end}", pod("a"))),
        ])
        .await;
        let cluster = watch_cluster(&url);
        let kind = cluster.resolve("pods").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
        let mut store = crate::store::Store::default();
        let mut syncs = 0;
        while syncs < 2 {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("watch message timeout")
                .expect("watch channel closed")
            {
                Msg::Reset { .. } => {
                    store.begin_reset();
                }
                Msg::Applied { key, obj, .. } => {
                    store.apply(key, *obj);
                }
                Msg::Deleted { key, .. } => {
                    store.remove(&key);
                }
                Msg::Synced { .. } => {
                    store.finish_sync();
                    syncs += 1;
                }
                _ => {}
            }
        }
        task.abort();
        assert_eq!(store.len(), 1);
        assert!(store.get("default/a").is_some());
        assert!(store.get("default/b").is_none());
    }

    #[tokio::test]
    async fn unsupported_streaming_watch_falls_back_to_list_watch() {
        let rejected = r#"{"kind":"Status","apiVersion":"v1","status":"Failure","message":"sendInitialEvents is not supported","reason":"BadRequest","code":400}"#.to_string();
        let listed = r#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"10"},"items":[{"apiVersion":"v1","kind":"Pod","metadata":{"name":"a","namespace":"default","resourceVersion":"10"}}]}"#.to_string();
        let (url, requests) =
            mock_watch_server(vec![("400 Bad Request", rejected), ("200 OK", listed)]).await;
        let cluster = watch_cluster(&url);
        let kind = cluster.resolve("pods").unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
        assert_eq!(receive_watch_result(rx).await, (1, true));
        task.abort();
        assert_eq!(cluster.streaming_lists.get(""), STREAMING_UNSUPPORTED);
        let requests = requests.lock().unwrap();
        assert!(requests[0].contains("sendInitialEvents=true"));
        assert!(!requests[1].contains("sendInitialEvents=true"));
        assert!(!requests[1].contains("watch=true"));
    }

    #[tokio::test]
    async fn storage_without_watch_progress_falls_back_to_list_watch() {
        // kine-backed servers such as KubeSolo accept the streaming watch,
        // then fail it with a 500 because the store cannot report progress.
        let rejected = "{\"type\":\"ERROR\",\"object\":{\"kind\":\"Status\",\"apiVersion\":\"v1\",\"status\":\"Failure\",\"message\":\"a watch stream was requested by the client but the required storage feature RequestWatchProgress is disabled\",\"reason\":\"InternalError\",\"code\":500}}\n".to_string();
        let listed = r#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"10"},"items":[{"apiVersion":"v1","kind":"Pod","metadata":{"name":"a","namespace":"default","resourceVersion":"10"}}]}"#.to_string();
        let (url, requests) =
            mock_watch_server(vec![("200 OK", rejected), ("200 OK", listed)]).await;
        let cluster = watch_cluster(&url);
        let kind = cluster.resolve("pods").unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
        assert_eq!(receive_watch_result(rx).await, (1, true));
        task.abort();
        assert_eq!(cluster.streaming_lists.get(""), STREAMING_UNSUPPORTED);
        let requests = requests.lock().unwrap();
        assert!(requests[0].contains("sendInitialEvents=true"));
        assert!(!requests[1].contains("sendInitialEvents=true"));
        assert!(!requests[1].contains("watch=true"));
    }

    const FORBIDDEN: &str = r#"{"kind":"Status","apiVersion":"v1","status":"Failure","message":"forbidden","reason":"Forbidden","code":403}"#;

    fn pod_list(version: u32, pods: &[(&str, u32)]) -> String {
        let items: Vec<_> = pods
            .iter()
            .map(|(name, rv)| serde_json::json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":name,"namespace":"default","resourceVersion":rv.to_string()}}))
            .collect();
        serde_json::json!({"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":version.to_string()},"items":items}).to_string()
    }

    #[tokio::test]
    async fn forbidden_watch_polls_with_a_list() {
        for streaming in [true, false] {
            let mut responses = Vec::new();
            if !streaming {
                responses.push(("200 OK", pod_list(10, &[("a", 1), ("b", 2)])));
            }
            responses.extend([
                ("403 Forbidden", FORBIDDEN.to_string()),
                ("200 OK", pod_list(10, &[("a", 1), ("b", 2)])),
                ("200 OK", pod_list(11, &[("b", 3), ("c", 4)])),
            ]);
            let (url, requests) = mock_watch_server(responses).await;
            let cluster = watch_cluster(&url);
            if !streaming {
                cluster.streaming_lists.mark_unsupported("");
            }
            let kind = cluster.resolve("pods").unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
            let mut store = crate::store::Store::default();
            let mut polling = false;
            let mut deleted = Vec::new();
            while !(store.get("default/c").is_some() && store.get("default/a").is_none()) {
                match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("poll message timeout")
                    .expect("watch channel closed")
                {
                    Msg::WatchPolling { .. } => polling = true,
                    Msg::Reset { .. } => {
                        store.begin_reset();
                    }
                    Msg::Applied { key, obj, .. } => {
                        store.apply(key, *obj);
                    }
                    Msg::Deleted { key, .. } => {
                        store.remove(&key);
                        deleted.push(key);
                    }
                    Msg::Synced { .. } => {
                        store.finish_sync();
                    }
                    Msg::WatchError { error, .. } => panic!("polling reported {error}"),
                    _ => {}
                }
            }
            task.abort();
            assert!(polling);
            assert!(store.synced);
            assert_eq!(store.len(), 2);
            assert_eq!(
                store
                    .get("default/b")
                    .unwrap()
                    .metadata
                    .resource_version
                    .as_deref(),
                Some("3")
            );
            assert_eq!(deleted, ["default/a"]);
            assert_eq!(
                cluster.streaming_lists.get(""),
                if streaming {
                    STREAMING_UNKNOWN
                } else {
                    STREAMING_UNSUPPORTED
                }
            );
            let requests = requests.lock().unwrap();
            assert_eq!(
                requests.iter().filter(|r| r.contains("watch=true")).count(),
                1,
                "{requests:?}"
            );
            let polls = &requests[requests.len() - 2..];
            assert!(
                polls.iter().all(|r| r.contains("resourceVersion=0")),
                "{requests:?}"
            );
        }
    }

    #[tokio::test]
    async fn forbidden_list_stays_an_error_without_polling() {
        let (url, requests) = mock_watch_server(vec![
            ("403 Forbidden", FORBIDDEN.to_string()),
            ("403 Forbidden", FORBIDDEN.to_string()),
        ])
        .await;
        let cluster = watch_cluster(&url);
        let kind = cluster.resolve("pods").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .expect("watch message timeout")
                .expect("watch channel closed")
            {
                Msg::WatchError { error, .. } => {
                    assert!(error.contains("forbidden"), "{error}");
                    break;
                }
                Msg::WatchPolling { .. } | Msg::Synced { .. } => {
                    panic!("a refused list must not start polling")
                }
                _ => {}
            }
        }
        task.abort();
        assert_eq!(cluster.streaming_lists.get(""), STREAMING_UNKNOWN);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("watch=true"));
        assert!(!requests[1].contains("watch=true"));
    }

    #[test]
    fn core_group_outranks_metrics() {
        // The fix for `pods` resolving to pods.metrics.k8s.io.
        assert!(group_priority("") > group_priority("metrics.k8s.io"));
        assert!(group_priority("apps") > group_priority("metrics.k8s.io"));
        assert!(group_priority("") > group_priority("apps"));
        assert_eq!(group_priority("custom.metrics.k8s.io"), 0);
        assert_eq!(group_priority("external.metrics.k8s.io"), 0);
        // All built-in Kubernetes API groups outrank third-party CRDs.
        for builtin in [
            "autoscaling",
            "extensions",
            "coordination.k8s.io",
            "apiextensions.k8s.io",
            "events.k8s.io",
            "discovery.k8s.io",
            "admissionregistration.k8s.io",
            "scheduling.k8s.io",
            "node.k8s.io",
            "certificates.k8s.io",
            "flowcontrol.apiserver.k8s.io",
            "resource.k8s.io",
        ] {
            assert!(
                group_priority(builtin) > group_priority("acme.example.io"),
                "{builtin} must outrank CRDs"
            );
        }
    }

    #[tokio::test]
    async fn bare_names_and_short_names_agree_on_priority_and_tie_breaking() {
        let mut cluster = Cluster::fake();
        cluster.apply_discovery(Discovery::from_legacy(vec![
            serde_json::json!({
                "groupVersion": "acme.io/v1",
                "resources": [{
                    "name": "leases",
                    "kind": "Lease",
                    "namespaced": true,
                    "verbs": ["list"],
                    "shortNames": ["ls"]
                }, {
                    "name": "widgets",
                    "kind": "Widget",
                    "namespaced": true,
                    "verbs": ["list"],
                    "shortNames": ["wg"]
                }]
            }),
            serde_json::json!({
                "groupVersion": "coordination.k8s.io/v1",
                "resources": [{
                    "name": "leases",
                    "kind": "Lease",
                    "namespaced": true,
                    "verbs": ["list"],
                    "shortNames": ["ls"]
                }]
            }),
            serde_json::json!({
                "groupVersion": "zeta.io/v1",
                "resources": [{
                    "name": "widgets",
                    "kind": "Widget",
                    "namespaced": true,
                    "verbs": ["list"],
                    "shortNames": ["wg"]
                }]
            }),
        ]));
        // Built-in `coordination.k8s.io` beats alphabetically earlier CRD `acme.io`.
        assert_eq!(
            cluster.resolve("leases").unwrap().ar.group,
            "coordination.k8s.io"
        );
        assert_eq!(
            cluster.resolve("lease").unwrap().ar.group,
            "coordination.k8s.io"
        );
        assert_eq!(
            cluster.resolve("ls").unwrap().ar.group,
            "coordination.k8s.io"
        );
        // Between equal-priority CRDs, bare plural, bare kind, and shortName all
        // pick the same alphabetically first group (`acme.io`).
        assert_eq!(cluster.resolve("widgets").unwrap().ar.group, "acme.io");
        assert_eq!(cluster.resolve("widget").unwrap().ar.group, "acme.io");
        assert_eq!(cluster.resolve("wg").unwrap().ar.group, "acme.io");
    }

    #[tokio::test]
    async fn streaming_lists_capability_is_tracked_per_api_group() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&requests);
        let service = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let uri = req.uri().to_string();
            seen.lock().unwrap().push(uri.clone());
            async move {
                let (code, body) = if uri.contains("/items")
                    && uri.contains("sendInitialEvents=true")
                {
                    (
                        400u16,
                        r#"{"kind":"Status","apiVersion":"v1","status":"Failure","message":"sendInitialEvents is not supported","reason":"BadRequest","code":400}"#,
                    )
                } else if uri.contains("/items") && uri.contains("watch=true") {
                    (200, "")
                } else if uri.contains("/items") {
                    (
                        200,
                        r#"{"apiVersion":"legacy.example.io/v1","kind":"ItemList","metadata":{"resourceVersion":"1"},"items":[]}"#,
                    )
                } else if uri.contains("/pods") && uri.contains("sendInitialEvents=true") {
                    (
                        200,
                        "{\"type\":\"BOOKMARK\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"resourceVersion\":\"10\",\"annotations\":{\"k8s.io/initial-events-end\":\"true\"}}}}\n",
                    )
                } else {
                    (200, "")
                };
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(code)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(body.as_bytes().to_vec()))
                        .unwrap(),
                )
            }
        });
        let mut cluster = Cluster::fake();
        cluster.client = Client::new(service, "default");
        let legacy_kind = Kind {
            ar: ApiResource::from_gvk(&kube::core::GroupVersionKind::gvk(
                "legacy.example.io",
                "v1",
                "Item",
            )),
            namespaced: true,
            scalable: false,
        };
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let task = cluster.spawn_watch(&legacy_kind, "default", None, None, 1, tx);
        assert_eq!(receive_watch_result(rx).await, (0, true));
        task.abort();
        assert_eq!(
            cluster.streaming_lists.get("legacy.example.io"),
            STREAMING_UNSUPPORTED
        );
        assert_eq!(cluster.streaming_lists.get(""), STREAMING_UNKNOWN);

        // Core pods still use streaming lists untouched by the legacy group.
        let pods = cluster.resolve("pods").unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let task = cluster.spawn_watch(&pods, "default", None, None, 2, tx);
        assert_eq!(receive_watch_result(rx).await, (0, true));
        task.abort();
        assert_eq!(cluster.streaming_lists.get(""), STREAMING_SUPPORTED);
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("/pods") && r.contains("sendInitialEvents=true"))
        );
    }

    #[tokio::test]
    async fn poll_lists_refreshes_objects_without_resource_version() {
        let metric_list = |cpu: &str| {
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "PodList",
                "metadata": {},
                "items": [{
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {"name": "a", "namespace": "default"},
                    "usage": {"cpu": cpu}
                }]
            })
            .to_string()
        };
        let (url, _requests) = mock_watch_server(vec![
            ("403 Forbidden", FORBIDDEN.to_string()),
            ("200 OK", metric_list("10m")),
            ("200 OK", metric_list("99m")),
        ])
        .await;
        let cluster = watch_cluster(&url);
        let kind = cluster.resolve("pods").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
        let mut seen_cpus = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen_cpus.len() < 2 {
                if let Some(Msg::Applied { obj, .. }) = rx.recv().await
                    && let Some(cpu) = obj.data["usage"]["cpu"].as_str()
                {
                    seen_cpus.push(cpu.to_string());
                }
            }
        })
        .await
        .expect("poll_lists must re-emit updates when resourceVersion is absent");
        task.abort();
        assert_eq!(seen_cpus, vec!["10m", "99m"]);
    }

    #[tokio::test]
    async fn http_410_on_watch_start_resets_state_and_backs_off() {
        let gone = r#"{"kind":"Status","apiVersion":"v1","status":"Failure","message":"too old resource version","reason":"Expired","code":410}"#.to_string();
        let (url, requests) = mock_watch_server(vec![
            ("200 OK", pod_list(1, &[("old", 1)])),
            ("410 Gone", gone.clone()),
            ("200 OK", pod_list(2, &[("mid", 2)])),
            ("410 Gone", gone),
            ("200 OK", pod_list(3, &[("fresh", 3)])),
        ])
        .await;
        let cluster = watch_cluster(&url);
        cluster.streaming_lists.mark_unsupported("");
        let kind = cluster.resolve("pods").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
        let mut sync_times = Vec::new();
        let mut last_name = String::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while sync_times.len() < 3 {
                match rx.recv().await.unwrap() {
                    Msg::Applied { obj, .. } => {
                        last_name = obj.metadata.name.unwrap_or_default();
                    }
                    Msg::Synced { .. } => sync_times.push(Instant::now()),
                    Msg::WatchError { error, .. } => panic!("410 must be benign, got {error}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("HTTP 410 watch start did not reset and re-list");
        task.abort();
        assert_eq!(last_name, "fresh");
        // Backoff grows from 200ms after first 410 to >= 400ms after second 410.
        assert!(sync_times[1].duration_since(sync_times[0]) >= Duration::from_millis(180));
        assert!(sync_times[2].duration_since(sync_times[1]) >= Duration::from_millis(360));
        let reqs = requests.lock().unwrap();
        assert!(reqs.iter().filter(|r| !r.contains("watch=true")).count() >= 3);
    }

    #[tokio::test]
    async fn watch_recovered_handles_split_bookmark_frames_and_rejects_oversized_non_json() {
        // (a) A resumed BOOKMARK JSON line split across two HTTP frames must
        // still parse and emit WatchRecovered.
        let watch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let watch_calls_svc = Arc::clone(&watch_calls);
        let mut cluster = Cluster::fake();
        cluster.streaming_lists.mark_unsupported("");
        cluster.client = Client::new(
            tower::service_fn(move |req: http::Request<kube::client::Body>| {
                let watch_calls = Arc::clone(&watch_calls_svc);
                async move {
                    let query = req.uri().query().unwrap_or("");
                    let (status, chunks, keep_open): (u16, Vec<hyper::body::Bytes>, bool) =
                        if !query.contains("watch=true") {
                            (
                                200,
                                vec![hyper::body::Bytes::from(pod_list(1, &[("a", 1)]))],
                                false,
                            )
                        } else if watch_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            (
                                503,
                                vec![hyper::body::Bytes::from_static(
                                    br#"{"kind":"Status","apiVersion":"v1","status":"Failure","reason":"ServiceUnavailable","message":"transient","code":503}"#,
                                )],
                                false,
                            )
                        } else {
                            (
                                200,
                                vec![
                                    hyper::body::Bytes::from_static(br#"{"type":"BOOK"#),
                                    hyper::body::Bytes::from_static(
                                        b"MARK\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"resourceVersion\":\"2\"}}}\n",
                                    ),
                                ],
                                true,
                            )
                        };
                    let frames = futures_util::stream::iter(
                        chunks
                            .into_iter()
                            .map(|b| Ok::<_, std::io::Error>(hyper::body::Frame::data(b))),
                    )
                    .chain(futures_util::stream::poll_fn(move |_| {
                        if keep_open {
                            Poll::Pending
                        } else {
                            Poll::Ready(None)
                        }
                    }));
                    Ok::<_, std::io::Error>(
                        http::Response::builder()
                            .status(status)
                            .body(http_body_util::StreamBody::new(frames))
                            .unwrap(),
                    )
                }
            }),
            "default",
        );

        let kind = cluster.resolve("pods").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let task = cluster.spawn_watch(&kind, "default", None, None, 1, tx);
        let mut saw_error = false;
        let mut saw_recovered = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !saw_recovered {
                match rx.recv().await.unwrap() {
                    Msg::WatchError { .. } => saw_error = true,
                    Msg::WatchRecovered { .. } => saw_recovered = true,
                    _ => {}
                }
            }
        })
        .await
        .expect("split-frame BOOKMARK did not emit WatchRecovered");
        task.abort();
        assert!(saw_error);
        assert!(saw_recovered);

        // (b) An unterminated >64 KiB non-JSON body containing `"ADDED"` must
        // stop buffering and NOT signal recovery.
        let failed = Arc::new(AtomicBool::new(true));
        let recovered_flag = Arc::new(AtomicBool::new(false));
        let recovered_notify = Arc::new(Notify::new());
        let mut body = WatchStatusBody {
            inner: kube::client::Body::empty(),
            failed: Arc::clone(&failed),
            recovered_flag: Arc::clone(&recovered_flag),
            recovered_notify: Arc::clone(&recovered_notify),
            line_buf: Vec::new(),
            inspected: false,
        };
        let mut oversized = b"<html>proxy error mentioning \"ADDED\" ".to_vec();
        oversized.resize(MAX_WATCH_INSPECT_BYTES + 1024, b'x');
        body.inspect_chunk(&oversized[..32 * 1024]);
        body.inspect_chunk(&oversized[32 * 1024..]);
        assert!(body.inspected);
        assert!(body.line_buf.is_empty());
        assert!(
            failed.load(Ordering::Acquire),
            "oversized non-JSON body must not clear watch_failed"
        );
        assert!(
            !recovered_flag.load(Ordering::Acquire),
            "oversized non-JSON body must not emit WatchRecovered"
        );
    }

    #[test]
    fn aliases_point_at_plurals() {
        // Every alias target should be non-empty and distinct from its short form.
        for (alias, target) in ALIASES {
            assert!(!target.is_empty());
            assert_ne!(alias, target);
        }
    }

    /// A minimal mock apiserver for discovery tests: `apps` (healthy, serves
    /// deployments), `broken.example.com` (its APIService backend is down —
    /// the per-group walk gets a 503, aggregated discovery gets a stale
    /// entry), and the core group (pods). When `supports_aggregated` is
    /// false it behaves like a pre-1.26 server and answers the aggregated
    /// request with the legacy document.
    pub(crate) async fn mock_apiserver(
        supports_aggregated: bool,
        include_broken: bool,
        serve_version: bool,
    ) -> String {
        mock_apiserver_with_requests(MockOptions {
            supports_aggregated,
            include_broken,
            serve_version,
            ..MockOptions::default()
        })
        .await
        .0
    }

    #[derive(Clone, Copy, Default)]
    pub(crate) struct MockOptions {
        pub supports_aggregated: bool,
        pub include_broken: bool,
        pub serve_version: bool,
        pub core_unreadable: bool,
        pub aggregated_unreadable: bool,
        pub groups_ignore_negotiation: bool,
        pub core_ignores_negotiation: bool,
        pub empty_aggregated_groups: bool,
        pub empty_aggregated_core: bool,
        pub null_verbs: bool,
    }

    pub(crate) async fn mock_apiserver_opts(opts: MockOptions) -> String {
        mock_apiserver_with_requests(opts).await.0
    }

    async fn mock_apiserver_with_requests(
        opts: MockOptions,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let MockOptions {
            supports_aggregated,
            serve_version,
            ..
        } = opts;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock apiserver");
        let addr = listener.local_addr().expect("local addr");

        fn route(path: &str, aggregated: bool, opts: MockOptions) -> (&'static str, String) {
            let include_broken = opts.include_broken;
            let broken_legacy = r#",{"name":"broken.example.com","versions":[{"groupVersion":"broken.example.com/v1beta1","version":"v1beta1"}],"preferredVersion":{"groupVersion":"broken.example.com/v1beta1","version":"v1beta1"}},{"name":"odd.example.com","versions":[{"groupVersion":"odd.example.com/v1alpha3","version":"v1alpha3"}],"preferredVersion":{"groupVersion":"odd.example.com/v1alpha3","version":"v1alpha3"}}"#;
            let broken_v2 = r#",{"metadata":{"name":"broken.example.com"},"versions":[{"version":"v1beta1","resources":[],"freshness":"Stale"}]}"#;
            // A mixed-version group modeled on the netbird.io operator: the
            // preferred version (v1) serves `widgets`, while `gadgets` is
            // only served at v1alpha1 — a preferred-version-only walk never
            // sees gadgets.
            let mixed_v2 = r#",{"metadata":{"name":"mixed.example.com"},"versions":[{"version":"v1","resources":[{"resource":"widgets","responseKind":{"group":"mixed.example.com","version":"v1","kind":"Widget"},"scope":"Namespaced","singularResource":"widget","shortNames":["zz","po","pods","shared","native","cross"],"verbs":["get","list","watch"]}],"freshness":"Current"},{"version":"v1alpha1","resources":[{"resource":"gadgets","responseKind":{"group":"mixed.example.com","version":"v1alpha1","kind":"Gadget"},"scope":"Namespaced","singularResource":"gadget","shortNames":["gd","shared"],"verbs":["get","list","watch"]},{"resource":"widgets","responseKind":{"kind":"Widget"},"scope":"Namespaced","shortNames":["oldwidget"],"verbs":["get","list","watch"]}],"freshness":"Current"}]}"#;
            let mixed_legacy = r#",{"name":"mixed.example.com","versions":[{"groupVersion":"mixed.example.com/v1","version":"v1"},{"groupVersion":"mixed.example.com/v1alpha1","version":"v1alpha1"}],"preferredVersion":{"groupVersion":"mixed.example.com/v1","version":"v1"}}"#;
            let capi_legacy = r#",{"name":"cluster.x-k8s.io","versions":[{"groupVersion":"cluster.x-k8s.io/v1beta1","version":"v1beta1"}],"preferredVersion":{"groupVersion":"cluster.x-k8s.io/v1beta1","version":"v1beta1"}}"#;
            let capi_v2 = r#",{"metadata":{"name":"cluster.x-k8s.io"},"versions":[{"version":"v1beta1","freshness":"Current","resources":[{"resource":"machinedeployments","responseKind":{"kind":"MachineDeployment"},"scope":"Namespaced","shortNames":["md","cross"],"verbs":["get","list","watch"]},{"resource":"machinedrainrules","responseKind":{"kind":"MachineDrainRule"},"scope":"Namespaced","verbs":["get","list","watch"]}]}]}"#;
            // Modeled on KubeVirt: subresources.kubevirt.io sends null verbs and
            // lists the parent resource that kubevirt.io actually serves.
            let null_verbs_v2 = r#",{"metadata":{"name":"kubevirt.io"},"versions":[{"version":"v1","resources":[{"resource":"virtualmachineinstances","responseKind":{"group":"kubevirt.io","version":"v1","kind":"VirtualMachineInstance"},"scope":"Namespaced","singularResource":"virtualmachineinstance","shortNames":["vmi"],"verbs":["get","list","watch"]}],"freshness":"Current"}]},{"metadata":{"name":"subresources.kubevirt.io"},"versions":[{"version":"v1","resources":[{"resource":"virtualmachineinstances","responseKind":{"group":"","version":"","kind":""},"scope":"Namespaced","singularResource":"","verbs":null,"subresources":[{"subresource":"console","responseKind":{"group":"","version":"","kind":""},"verbs":null}]}],"freshness":"Current"}]}"#;
            match (path, aggregated) {
                ("/apis", true) if opts.groups_ignore_negotiation => route(path, false, opts),
                ("/api", true) if opts.core_ignores_negotiation => route(path, false, opts),
                ("/apis", true) if opts.empty_aggregated_groups => (
                    "200 OK",
                    r#"{"kind":"APIGroupDiscoveryList","apiVersion":"apidiscovery.k8s.io/v2","items":[]}"#.into(),
                ),
                ("/api", true) if opts.empty_aggregated_core => (
                    "200 OK",
                    r#"{"kind":"APIGroupDiscoveryList","apiVersion":"apidiscovery.k8s.io/v2","items":[]}"#.into(),
                ),
                ("/apis", true) if opts.aggregated_unreadable => (
                    "200 OK",
                    r#"{"kind":"APIGroupDiscoveryList","apiVersion":"apidiscovery.k8s.io/v2","metadata":{},"items":[{"metadata":{"name":"apps"},"versions":"not-a-list"}]}"#.into(),
                ),
                ("/api/v1", _) if opts.core_unreadable => (
                    "200 OK",
                    r#"{"kind":"APIResourceList","apiVersion":"v1alpha3","groupVersion":"v1","resources":[]}"#.into(),
                ),
                ("/version", _) => (
                    "200 OK",
                    r#"{"major":"1","minor":"36","gitVersion":"v1.36.2-eks-bca9cf6","gitCommit":"abc123","gitTreeState":"clean","buildDate":"2026-08-20T00:00:00Z","goVersion":"go1.25.0","compiler":"gc","platform":"linux/amd64"}"#.into(),
                ),
                ("/apis", true) => (
                    "200 OK",
                    format!(
                        r#"{{"kind":"APIGroupDiscoveryList","apiVersion":"apidiscovery.k8s.io/v2","metadata":{{}},"items":[{{"metadata":{{"name":"apps"}},"versions":[{{"version":"v1","resources":[{{"resource":"deployments","responseKind":{{"group":"apps","version":"v1","kind":"Deployment"}},"scope":"Namespaced","singularResource":"deployment","verbs":["get","list","watch"]}}],"freshness":"Current"}}]}}{mixed_v2}{capi_v2}{}{}]}}"#,
                        if include_broken { broken_v2 } else { "" },
                        if opts.null_verbs { null_verbs_v2 } else { "" }
                    ),
                ),
                ("/api", true) => (
                    "200 OK",
                    r#"{"kind":"APIGroupDiscoveryList","apiVersion":"apidiscovery.k8s.io/v2","metadata":{},"items":[{"metadata":{"name":""},"versions":[{"version":"v1","resources":[{"resource":"pods","responseKind":{"group":"","version":"v1","kind":"Pod"},"scope":"Namespaced","singularResource":"pod","shortNames":["native"],"verbs":["get","list","watch"]}],"freshness":"Current"}]}]}"#.into(),
                ),
                ("/apis", false) => (
                    "200 OK",
                    format!(
                        r#"{{"kind":"APIGroupList","apiVersion":"v1","groups":[{{"name":"apps","versions":[{{"groupVersion":"apps/v1","version":"v1"}}],"preferredVersion":{{"groupVersion":"apps/v1","version":"v1"}}}}{mixed_legacy}{capi_legacy}{}]}}"#,
                        if include_broken { broken_legacy } else { "" }
                    ),
                ),
                ("/api", false) => (
                    "200 OK",
                    r#"{"kind":"APIVersions","versions":["v1"],"serverAddressByClientCIDRs":[]}"#.into(),
                ),
                ("/apis/cluster.x-k8s.io/v1beta1", _) => (
                    "200 OK",
                    r#"{"kind":"APIResourceList","groupVersion":"cluster.x-k8s.io/v1beta1","resources":[{"name":"machinedeployments","kind":"MachineDeployment","singularName":"machinedeployment","namespaced":true,"shortNames":["md","cross"],"verbs":["get","list","watch"]},{"name":"machinedrainrules","kind":"MachineDrainRule","singularName":"machinedrainrule","namespaced":true,"verbs":["get","list","watch"]}]}"#.into(),
                ),
                ("/apis/apps/v1", _) => (
                    "200 OK",
                    r#"{"kind":"APIResourceList","apiVersion":"v1","groupVersion":"apps/v1","resources":[{"name":"deployments","singularName":"deployment","namespaced":true,"kind":"Deployment","verbs":["get","list","watch"]}]}"#.into(),
                ),
                ("/api/v1", _) => (
                    "200 OK",
                    r#"{"kind":"APIResourceList","apiVersion":"v1","groupVersion":"v1","resources":[{"name":"pods","singularName":"pod","shortNames":["native"],"namespaced":true,"kind":"Pod","verbs":["get","list","watch"]}]}"#.into(),
                ),
                ("/apis/mixed.example.com/v1", _) => (
                    "200 OK",
                    r#"{"kind":"APIResourceList","apiVersion":"v1","groupVersion":"mixed.example.com/v1","resources":[{"name":"widgets","singularName":"widget","shortNames":["zz","po","pods","shared","native","cross"],"namespaced":true,"kind":"Widget","verbs":["get","list","watch"]}]}"#.into(),
                ),
                ("/apis/mixed.example.com/v1alpha1", _) => (
                    "200 OK",
                    r#"{"kind":"APIResourceList","apiVersion":"v1","groupVersion":"mixed.example.com/v1alpha1","resources":[{"name":"gadgets","singularName":"gadget","shortNames":["gd","shared"],"namespaced":true,"kind":"Gadget","verbs":["get","list","watch"]}]}"#.into(),
                ),
                ("/apis/odd.example.com/v1alpha3", _) => (
                    "200 OK",
                    r#"{"kind":"APIResourceList","apiVersion":"v1alpha3","groupVersion":"odd.example.com/v1alpha3","resources":[{"name":"oddities","singularName":"oddity","namespaced":true,"kind":"Oddity","verbs":["get","list","watch"]}]}"#.into(),
                ),
                ("/apis/broken.example.com/v1beta1", _) => (
                    "503 Service Unavailable",
                    r#"{"kind":"Status","apiVersion":"v1","status":"Failure","message":"service unavailable","reason":"ServiceUnavailable","code":503}"#.into(),
                ),
                _ => ("404 Not Found", r#"{"kind":"Status","apiVersion":"v1","status":"Failure","reason":"NotFound","code":404}"#.into()),
            }
        }

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let (r, mut w) = sock.split();
                    let mut reader = BufReader::new(r);
                    // Serve sequential keep-alive requests on the connection.
                    loop {
                        let mut request_line = String::new();
                        if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let path = request_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_string();
                        recorded.lock().unwrap().push(path.clone());
                        let mut wants_aggregated = false;
                        loop {
                            let mut header = String::new();
                            if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
                                return;
                            }
                            if header == "\r\n" {
                                break;
                            }
                            let header = header.to_ascii_lowercase();
                            if header.starts_with("accept:")
                                && header.contains("apidiscovery.k8s.io")
                            {
                                wants_aggregated = true;
                            }
                        }
                        // Leave the version request unanswered to prove the
                        // optional lookup has its own deadline and cannot
                        // hold an otherwise healthy connection open.
                        if path == "/version" && !serve_version {
                            continue;
                        }
                        let (status, body) =
                            route(&path, wants_aggregated && supports_aggregated, opts);
                        let response = format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if w.write_all(response.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), requests)
    }

    pub(crate) async fn connect_mock(url: String) -> Result<Cluster> {
        let mut config = Config::new(url.parse().expect("mock url"));
        // The client's default retry policy (15 attempts, exponential
        // backoff) turns the mock's deliberate 503 into a ~4-minute stall;
        // retrying is not what these tests exercise.
        config.default_retry = false;
        Cluster::from_config(
            config,
            "test".into(),
            None,
            String::new(),
            None,
            false,
            false,
        )
        .await
    }

    #[tokio::test]
    async fn empty_aggregated_lists_do_not_trigger_legacy_discovery() {
        for (empty_groups, empty_core) in [(true, false), (false, true), (true, true)] {
            let (url, requests) = mock_apiserver_with_requests(MockOptions {
                supports_aggregated: true,
                serve_version: true,
                empty_aggregated_groups: empty_groups,
                empty_aggregated_core: empty_core,
                ..MockOptions::default()
            })
            .await;
            let cluster = connect_mock(url).await.unwrap();
            assert_eq!(cluster.resolve("deployments").is_none(), empty_groups);
            assert_eq!(
                cluster.catalog.iter().any(|name| name == "pods"),
                !empty_core
            );
            assert!(cluster.discovery_warnings.is_empty());
            assert!(cluster.discovery_fallback.is_none());
            let mut requests = requests.lock().unwrap().clone();
            requests.sort();
            assert_eq!(requests, ["/api", "/apis", "/version"]);
        }
    }

    #[tokio::test]
    async fn short_names_do_not_need_extra_discovery_requests() {
        for aggregated in [true, false] {
            let (url, requests) = mock_apiserver_with_requests(MockOptions {
                supports_aggregated: aggregated,
                serve_version: true,
                ..MockOptions::default()
            })
            .await;
            let cluster = connect_mock(url).await.unwrap();
            assert_eq!(cluster.resolve("md").unwrap().ar.kind, "MachineDeployment");
            let mut requests = requests.lock().unwrap().clone();
            requests.sort();
            let mut expected = vec!["/api", "/apis", "/version"];
            if !aggregated {
                expected.extend([
                    "/apis",
                    "/api/v1",
                    "/apis/apps/v1",
                    "/apis/cluster.x-k8s.io/v1beta1",
                    "/apis/mixed.example.com/v1",
                    "/apis/mixed.example.com/v1alpha1",
                ]);
            }
            expected.sort();
            assert_eq!(requests, expected);
        }
    }

    #[tokio::test]
    async fn discovery_tolerates_broken_apiservice() {
        // A dead aggregated API backend (e.g. metrics-server) must not make
        // the whole cluster unconnectable: aggregated discovery serves the
        // broken group as stale instead of 503ing.
        let url = mock_apiserver(true, true, true).await;
        let cluster = connect_mock(url)
            .await
            .expect("connect with broken APIService");
        assert!(cluster.resolve("deployments").is_some());
        assert!(cluster.resolve("pods").is_some());
        assert!(cluster.discovery_warnings.is_empty());
        assert!(cluster.discovery_fallback.is_none());
    }

    #[test]
    fn server_version_is_terminal_safe_and_bounded() {
        assert_eq!(
            sanitize_server_version("v1.36.2\u{1b}[31m\nforged\u{7}"),
            "v1.36.2[31mforged"
        );
        let long = "v".repeat(SERVER_VERSION_MAX_CHARS + 20);
        let clean = sanitize_server_version(&long);
        assert_eq!(clean.chars().count(), SERVER_VERSION_MAX_CHARS);
        assert!(clean.ends_with('…'));
    }

    #[tokio::test]
    async fn connection_captures_apiserver_version() {
        let url = mock_apiserver(true, false, true).await;
        let cluster = connect_mock(url)
            .await
            .expect("connect to versioned server");
        assert_eq!(cluster.server_version, "v1.36.2-eks-bca9cf6");
    }

    #[tokio::test]
    async fn version_timeout_does_not_block_an_otherwise_healthy_connection() {
        let url = mock_apiserver(true, false, false).await;
        let cluster = tokio::time::timeout(Duration::from_secs(1), connect_mock(url))
            .await
            .expect("optional version lookup must be bounded")
            .expect("discovery still succeeds");
        assert!(cluster.server_version.is_empty());
        assert!(cluster.resolve("pods").is_some());
    }

    #[tokio::test]
    async fn discovery_falls_back_without_aggregated_support() {
        // Pre-1.26 servers answer the aggregated request with the legacy
        // document, which deserializes as an *empty* group list (not an
        // error) — discovery must detect that and take the per-group walk.
        let url = mock_apiserver(false, false, true).await;
        let cluster = connect_mock(url)
            .await
            .expect("connect via legacy discovery walk");
        assert!(cluster.resolve("deployments").is_some());
        assert!(cluster.resolve("pods").is_some());
        assert!(cluster.discovery_warnings.is_empty());
        assert!(cluster.discovery_fallback.is_none());
    }

    /// Asserts every kind of the mixed-version group resolved: `widgets` at
    /// the preferred v1, `gadgets` only served at v1alpha1. A discovery walk
    /// limited to each group's preferred version loses gadgets entirely
    /// (the netbird.io bug: `:sidecarprofiles.netbird.io` -> no match).
    fn assert_mixed_group(cluster: &Cluster) {
        assert!(cluster.resolve("oldwidget").is_none());
        assert!(cluster.resolve("statusalias").is_none());
        assert_eq!(cluster.resolve("zz").unwrap().ar.version, "v1");
        assert_eq!(cluster.resolve("gd").unwrap().ar.version, "v1alpha1");
        let widgets = cluster.resolve("widgets").expect("widgets resolves");
        assert_eq!(widgets.ar.version, "v1");
        let gadgets = cluster.resolve("gadgets").expect("gadgets resolves");
        assert_eq!(gadgets.ar.version, "v1alpha1");
        assert!(cluster.resolve("gadgets.mixed.example.com").is_some());
        assert!(
            cluster
                .catalog
                .contains(&"gadgets.mixed.example.com".into())
        );
    }

    #[tokio::test]
    async fn aggregated_discovery_includes_non_preferred_versions() {
        let url = mock_apiserver(true, false, true).await;
        let cluster = connect_mock(url).await.expect("connect aggregated");
        assert_mixed_group(&cluster);
    }

    #[tokio::test]
    async fn legacy_discovery_includes_non_preferred_versions() {
        let url = mock_apiserver(false, false, true).await;
        let cluster = connect_mock(url).await.expect("connect legacy");
        assert_mixed_group(&cluster);
    }

    #[tokio::test]
    async fn legacy_walk_skips_unreadable_groups_with_warnings() {
        let url = mock_apiserver(false, true, true).await;
        let cluster = connect_mock(url)
            .await
            .expect("connect despite unreadable groups");
        assert!(cluster.resolve("deployments").is_some());
        assert!(cluster.resolve("pods").is_some());
        assert!(cluster.resolve("oddities").is_none());
        let warnings = &cluster.discovery_warnings;
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("API discovery could not read broken.example.com/v1beta1: ")),
            "{warnings:?}"
        );
        let odd = warnings
            .iter()
            .find(|w| w.starts_with("API discovery could not read odd.example.com/v1alpha3: "))
            .expect("v1alpha3 group is named");
        assert!(odd.contains("expected v1"), "{odd}");
        assert_eq!(odd.matches("expected v1").count(), 1, "{odd}");
        assert!(cluster.discovery_fallback.is_none());
    }

    #[tokio::test]
    async fn legacy_walk_fails_when_the_core_group_is_unreadable() {
        let url = mock_apiserver_opts(MockOptions {
            supports_aggregated: false,
            serve_version: true,
            core_unreadable: true,
            ..MockOptions::default()
        })
        .await;
        let err = connect_mock(url)
            .await
            .err()
            .expect("a cluster without a readable core group is unusable");
        let text = format!("{err:#}");
        assert!(text.contains("reading core API group v1"), "{text}");
        assert!(text.contains("expected v1"), "{text}");
    }

    #[tokio::test]
    async fn aggregated_discovery_tolerates_null_verbs() {
        let (url, requests) = mock_apiserver_with_requests(MockOptions {
            supports_aggregated: true,
            serve_version: true,
            null_verbs: true,
            ..MockOptions::default()
        })
        .await;
        let cluster = connect_mock(url).await.expect("connect aggregated");
        assert!(cluster.discovery_fallback.is_none());
        assert!(cluster.discovery_warnings.is_empty());
        assert!(cluster.resolve("deployments").is_some());
        let vmi = cluster
            .resolve("virtualmachineinstances")
            .expect("the listable group owns the bare name");
        assert_eq!(vmi.ar.group, "kubevirt.io");
        assert!(
            cluster
                .resolve("virtualmachineinstances.subresources.kubevirt.io")
                .is_none()
        );
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == "/apis/apps/v1"),
            "aggregated discovery must not fall back to the per-group walk"
        );
    }

    #[tokio::test]
    async fn failed_aggregated_discovery_is_reported_but_not_counted_as_skipped() {
        let url = mock_apiserver_opts(MockOptions {
            supports_aggregated: true,
            serve_version: true,
            aggregated_unreadable: true,
            ..MockOptions::default()
        })
        .await;
        let cluster = connect_mock(url).await.expect("legacy walk still connects");
        assert!(cluster.resolve("deployments").is_some());
        assert!(cluster.resolve("pods").is_some());
        assert!(cluster.discovery_warnings.is_empty());
        let note = cluster
            .discovery_fallback
            .as_deref()
            .expect("the fallback reason is kept");
        assert!(
            note.starts_with("Aggregated API discovery failed: "),
            "{note}"
        );
        assert!(
            note.ends_with("Sofka read each API group separately."),
            "{note}"
        );
    }
}
