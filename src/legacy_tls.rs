use std::{fmt, future::Future, pin::Pin, sync::Arc, task::Poll, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use http::{HeaderValue, Request, Response, Uri};
use hyper::rt::{Read, Write};
use hyper_rustls::{
    ConfigBuilderExt, FixedServerNameResolver, HttpsConnector, HttpsConnectorBuilder,
};
use hyper_timeout::TimeoutConnector;
use hyper_util::{
    client::legacy::connect::{
        Connection, HttpConnector,
        proxy::{SocksV5, Tunnel},
    },
    rt::TokioExecutor,
};
use k8s_openapi::jiff::{SignedDuration, Timestamp};
use kube::{
    Config,
    client::{Body, ClientBuilder, ConfigExt, DynBody, middleware::AuthLayer, retry::RetryPolicy},
    config::{AuthInfo, ExecConfig},
};
use rustls::{
    ClientConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    sign::{CertifiedKey, SingleCertAndKey},
};
use secrecy::{ExposeSecret, SecretSlice, SecretString};
use serde::Deserialize;
use tower::{BoxError, Service, ServiceBuilder, ServiceExt, retry::RetryLayer, util::BoxService};
use tower_http::{ServiceExt as _, decompression::DecompressionLayer, trace::TraceLayer};
use x509_parser::prelude::*;

#[cfg(test)]
use crate::k8s::proxy::socks5_credentials;
use crate::k8s::proxy::{
    normalize_socks5_proxy, socks5_with_auth, strip_userinfo, tunnel_with_auth,
};

type Builder = ClientBuilder<BoxService<Request<Body>, Response<Box<DynBody>>, BoxError>>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct NoRetry;

#[derive(Clone)]
struct ConditionalRetryPolicy(RetryPolicy);

impl<B, E> tower::retry::Policy<Request<Body>, Response<B>, E> for ConditionalRetryPolicy
where
    RetryPolicy: tower::retry::Policy<Request<Body>, Response<B>, E>,
{
    type Future = <RetryPolicy as tower::retry::Policy<Request<Body>, Response<B>, E>>::Future;

    fn retry(
        &mut self,
        req: &mut Request<Body>,
        result: &mut Result<Response<B>, E>,
    ) -> Option<Self::Future> {
        if req.extensions().get::<NoRetry>().is_some() {
            return None;
        }
        self.0.retry(req, result)
    }

    fn clone_request(&mut self, req: &Request<Body>) -> Option<Request<Body>> {
        if req.extensions().get::<NoRetry>().is_some() {
            return None;
        }
        self.0.clone_request(req)
    }
}

const EXEC_PLUGIN_TIMEOUT: Duration = Duration::from_secs(30);
const EXEC_TOKEN_REFRESH_MARGIN: SignedDuration = SignedDuration::from_secs(60);

#[derive(Debug)]
pub(crate) enum ExecAuthError {
    MissingCommand,
    MissingClusterInfo,
    Start(std::io::Error),
    TimedOut(Duration),
    Run {
        status: std::process::ExitStatus,
        stderr: Vec<u8>,
    },
    Parse(String),
    EmptyStatus,
    InvalidExpiration(String),
    InvalidToken(String),
}

impl fmt::Display for ExecAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCommand => f.write_str("exec auth plugin has no command"),
            Self::MissingClusterInfo => {
                f.write_str("exec auth plugin requires cluster info, but none was loaded")
            }
            Self::Start(err) => write!(f, "starting exec auth plugin: {err}"),
            Self::TimedOut(duration) => {
                write!(
                    f,
                    "Authentication command timed out after {}s.",
                    duration.as_secs()
                )
            }
            Self::Run { status, .. } => write!(f, "exec auth plugin exited with {status}"),
            Self::Parse(err) => write!(f, "parsing exec auth plugin output: {err}"),
            Self::EmptyStatus => f.write_str(
                "Authentication command failed. Log in with your credential provider, then retry.",
            ),
            Self::InvalidExpiration(err) => {
                write!(f, "invalid exec credential expirationTimestamp: {err}")
            }
            Self::InvalidToken(err) => write!(f, "invalid bearer token from exec plugin: {err}"),
        }
    }
}

impl std::error::Error for ExecAuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Start(err) => Some(err),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct ExecCredentialOutput {
    status: Option<ExecCredentialStatusOutput>,
}

#[derive(Deserialize)]
struct ExecCredentialStatusOutput {
    #[serde(rename = "expirationTimestamp")]
    expiration_timestamp: Option<String>,
    token: Option<String>,
    #[serde(rename = "clientCertificateData")]
    client_certificate_data: Option<String>,
    #[serde(rename = "clientKeyData")]
    client_key_data: Option<String>,
}

struct ExecResult {
    token: Option<SecretString>,
    client_cert_pem: Option<String>,
    client_key_pem: Option<SecretString>,
    expiration: Option<Timestamp>,
}

async fn run_exec_plugin(exec: &ExecConfig) -> std::result::Result<ExecResult, ExecAuthError> {
    let command = exec
        .command
        .as_deref()
        .ok_or(ExecAuthError::MissingCommand)?;

    let mut spec = serde_json::json!({ "interactive": false });
    if exec.provide_cluster_info {
        let cluster = exec
            .cluster
            .as_ref()
            .ok_or(ExecAuthError::MissingClusterInfo)?;
        spec["cluster"] =
            serde_json::to_value(cluster).map_err(|e| ExecAuthError::Parse(e.to_string()))?;
    }
    let exec_info = serde_json::json!({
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
        .env("KUBERNETES_EXEC_INFO", exec_info.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for name in exec.drop_env.iter().flatten() {
        cmd.env_remove(name);
    }

    #[cfg(unix)]
    if crate::k8s::should_detach_exec_plugins() {
        // Detach from any controlling terminal so plugins attempting to open
        // /dev/tty (e.g. AWS CLI MFA prompts) fail immediately instead of
        // hanging behind the TUI.
        // SAFETY: setsid() is async-signal-safe and has no preconditions.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        if std::env::var("KUBE_RS_UNSTABLE_CREATE_NO_WINDOW").is_ok_and(|s| s == "1") {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    }

    let child = cmd.spawn().map_err(ExecAuthError::Start)?;
    let out = tokio::time::timeout(EXEC_PLUGIN_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| ExecAuthError::TimedOut(EXEC_PLUGIN_TIMEOUT))?
        .map_err(ExecAuthError::Start)?;

    if !out.status.success() {
        return Err(ExecAuthError::Run {
            status: out.status,
            stderr: out.stderr,
        });
    }

    let creds: ExecCredentialOutput = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_yaml::from_slice(&out.stdout))
        .map_err(|e| ExecAuthError::Parse(e.to_string()))?;
    let status = creds.status.ok_or(ExecAuthError::EmptyStatus)?;
    let expiration = status
        .expiration_timestamp
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<Timestamp>()
                .map_err(|e| ExecAuthError::InvalidExpiration(e.to_string()))
        })
        .transpose()?;

    Ok(ExecResult {
        token: status
            .token
            .filter(|t| !t.is_empty())
            .map(SecretString::from),
        client_cert_pem: status.client_certificate_data.filter(|c| !c.is_empty()),
        client_key_pem: status
            .client_key_data
            .filter(|k| !k.is_empty())
            .map(SecretString::from),
        expiration,
    })
}

fn bearer_header(token: &str) -> std::result::Result<HeaderValue, ExecAuthError> {
    let mut value = HeaderValue::try_from(format!("Bearer {token}"))
        .map_err(|e| ExecAuthError::InvalidToken(e.to_string()))?;
    value.set_sensitive(true);
    Ok(value)
}

#[derive(Clone)]
enum ExecTokenAuth {
    Static(HeaderValue),
    Refreshable(Arc<tokio::sync::Mutex<ExecTokenState>>),
}

struct ExecTokenState {
    header: HeaderValue,
    expiration: Option<Timestamp>,
    exec: ExecConfig,
}

impl ExecTokenAuth {
    fn new(
        token: SecretString,
        expiration: Option<Timestamp>,
        exec: ExecConfig,
    ) -> std::result::Result<Self, ExecAuthError> {
        let header = bearer_header(token.expose_secret())?;
        Ok(match expiration {
            None => Self::Static(header),
            Some(expiry) => Self::Refreshable(Arc::new(tokio::sync::Mutex::new(ExecTokenState {
                header,
                expiration: Some(expiry),
                exec,
            }))),
        })
    }

    async fn header(&self) -> std::result::Result<HeaderValue, ExecAuthError> {
        match self {
            Self::Static(header) => Ok(header.clone()),
            Self::Refreshable(state) => {
                let mut guard = state.lock().await;
                if let Some(expiry) = guard.expiration
                    && Timestamp::now() + EXEC_TOKEN_REFRESH_MARGIN >= expiry
                {
                    let exec = guard.exec.clone();
                    let refreshed = run_exec_plugin(&exec).await?;
                    let token = refreshed.token.ok_or(ExecAuthError::EmptyStatus)?;
                    guard.header = bearer_header(token.expose_secret())?;
                    guard.expiration = refreshed.expiration;
                }
                Ok(guard.header.clone())
            }
        }
    }
}

#[derive(Clone)]
struct SharedAuthLayer(Arc<AuthLayer>);

impl<S> tower::Layer<S> for SharedAuthLayer {
    type Service = <AuthLayer as tower::Layer<S>>::Service;

    fn layer(&self, inner: S) -> Self::Service {
        self.0.layer(inner)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BearerAuthUnavailable {
    ClientCertificate,
    BasicAuth,
    UnsupportedAuthProvider,
    Impersonation,
    InCluster,
    None,
    Disconnected,
}

impl BearerAuthUnavailable {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::ClientCertificate => {
                "kubeconfig bearer token unavailable: active context authenticates with a client certificate"
            }
            Self::BasicAuth => {
                "kubeconfig bearer token unavailable: active context uses basic auth, not a bearer token"
            }
            Self::UnsupportedAuthProvider => {
                "kubeconfig bearer token unavailable: only oidc auth-provider is supported"
            }
            Self::Impersonation => {
                "kubeconfig bearer token unavailable: active context uses Kubernetes impersonation"
            }
            Self::InCluster => {
                "kubeconfig bearer token unavailable: active connection uses in-cluster service account credentials, not a kubeconfig context"
            }
            Self::None => "kubeconfig bearer token unavailable: active context has no bearer token",
            Self::Disconnected => "kubeconfig bearer token unavailable: not connected to a cluster",
        }
    }
}

#[derive(Clone)]
pub(crate) struct KubeBearerAuth(KubeBearerAuthKind);

#[derive(Clone)]
enum KubeBearerAuthKind {
    Exec {
        auth: ExecTokenAuth,
        command: String,
    },
    Layer(Arc<AuthLayer>),
    Unavailable(BearerAuthUnavailable),
    #[cfg(test)]
    Pending(Arc<std::sync::atomic::AtomicUsize>),
}

impl KubeBearerAuth {
    pub(crate) fn unavailable(reason: BearerAuthUnavailable) -> Self {
        Self(KubeBearerAuthKind::Unavailable(reason))
    }

    pub(crate) async fn header(&self) -> std::result::Result<HeaderValue, String> {
        match &self.0 {
            KubeBearerAuthKind::Exec { auth, command } => auth
                .header()
                .await
                .map_err(|err| crate::k8s::format_exec_auth_error(&err, command)),
            KubeBearerAuthKind::Layer(layer) => {
                use tower::Layer as _;
                let svc = tower::service_fn(|req: Request<Body>| async move {
                    Ok::<_, BoxError>(Response::new(
                        req.headers().get(http::header::AUTHORIZATION).cloned(),
                    ))
                });
                let mut layered = layer.layer(svc);
                let resp = layered
                    .ready()
                    .await
                    .map_err(|err| format!("kubeconfig bearer token unavailable: {err}"))?
                    .call(Request::new(Body::empty()))
                    .await
                    .map_err(|err| format!("kubeconfig bearer token unavailable: {err}"))?;
                let mut value = resp.into_body().ok_or_else(|| {
                    "kubeconfig bearer token unavailable: auth layer produced no Authorization header"
                        .to_string()
                })?;
                let bytes = value.as_bytes();
                if !bytes
                    .get(..7)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"Bearer "))
                    || bytes.len() <= 7
                {
                    return Err(
                        "kubeconfig bearer token unavailable: active context did not provide a bearer token"
                            .into(),
                    );
                }
                value.set_sensitive(true);
                Ok(value)
            }
            KubeBearerAuthKind::Unavailable(reason) => Err(reason.message().into()),
            #[cfg(test)]
            KubeBearerAuthKind::Pending(counter) => {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::pending::<()>().await;
                unreachable!()
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn static_token(token: &str) -> Self {
        Self(KubeBearerAuthKind::Exec {
            auth: ExecTokenAuth::Static(bearer_header(token).expect("valid test bearer token")),
            command: String::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn counting_pending(counter: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self(KubeBearerAuthKind::Pending(counter))
    }
}

#[derive(Clone)]
struct ExecTokenLayer {
    auth: ExecTokenAuth,
}

impl<S> tower::Layer<S> for ExecTokenLayer {
    type Service = ExecTokenService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ExecTokenService {
            inner,
            auth: self.auth.clone(),
        }
    }
}

#[derive(Clone)]
struct ExecTokenService<S> {
    inner: S,
    auth: ExecTokenAuth,
}

impl<S> Service<Request<Body>> for ExecTokenService<S>
where
    S: Service<Request<Body>> + Clone + Send + 'static,
    S::Response: Send + 'static,
    S::Error: Into<BoxError> + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        let auth = self.auth.clone();
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            let header = auth.header().await.map_err(BoxError::from)?;
            req.headers_mut()
                .insert(http::header::AUTHORIZATION, header);
            inner
                .ready()
                .await
                .map_err(Into::into)?
                .call(req)
                .await
                .map_err(Into::into)
        })
    }
}

fn has_non_exec_auth(auth: &AuthInfo) -> bool {
    auth.auth_provider.is_some()
        || (auth.username.is_some() && auth.password.is_some())
        || auth
            .token
            .as_ref()
            .is_some_and(|t| !t.expose_secret().is_empty())
        || auth.token_file.is_some()
}

fn has_static_client_cert(auth: &AuthInfo) -> bool {
    auth.client_certificate
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        || auth
            .client_certificate_data
            .as_deref()
            .is_some_and(|s| !s.is_empty())
}

fn has_impersonation(auth: &AuthInfo) -> bool {
    auth.impersonate.as_deref().is_some_and(|s| !s.is_empty())
        || auth
            .impersonate_uid
            .as_deref()
            .is_some_and(|s| !s.is_empty())
        || auth
            .impersonate_groups
            .as_ref()
            .is_some_and(|groups| !groups.is_empty())
        || auth
            .impersonate_user_extra
            .as_ref()
            .is_some_and(|extra| !extra.is_empty())
}

fn normalize_oidc_issuer(auth: &mut AuthInfo) {
    let Some(provider) = auth.auth_provider.as_mut() else {
        return;
    };
    if provider.name != "oidc" {
        return;
    }
    if let Some(issuer) = provider.config.get_mut("idp-issuer-url") {
        let trimmed_len = issuer.trim_end_matches('/').len();
        issuer.truncate(trimmed_len);
    }
}

fn ensure_trailing_newline(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    if out.last().is_some_and(|&b| b != b'\n') {
        out.push(b'\n');
    }
    out
}

#[cfg(test)]
pub(crate) async fn client_builder(
    config: Config,
    allow_v1: bool,
    no_tls_resumption: bool,
) -> Result<Builder> {
    client_builder_with_certificate(config, allow_v1, no_tls_resumption)
        .await
        .map(|(builder, _, _)| builder)
}

pub(crate) async fn client_builder_with_certificate(
    config: Config,
    allow_v1: bool,
    no_tls_resumption: bool,
) -> Result<(Builder, Option<Vec<u8>>, KubeBearerAuth)> {
    // Every client goes through `connect`: kube-rs builds its own connector
    // with no way to enable TCP keepalive on it.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
    let roots = crate::server_tls::pinned_server_roots(&config);

    let mut auth: Option<SharedAuthLayer> = None;
    let mut exec_token: Option<ExecTokenLayer> = None;
    let mut expiration: Option<Timestamp> = None;
    let mut certificate: Option<Vec<u8>> = None;
    let bearer_auth: KubeBearerAuth;

    let mut tls = if !has_non_exec_auth(&config.auth_info)
        && let Some(exec) = config.auth_info.exec.as_ref()
    {
        // Execute the kubeconfig exec plugin once asynchronously without a
        // controlling terminal, instead of letting kube-rs spawn it
        // synchronously multiple times across auth, TLS, and ClientBuilder.
        let exec_result = run_exec_plugin(exec).await?;
        if let (Some(cert_pem), Some(key_pem)) =
            (exec_result.client_cert_pem, exec_result.client_key_pem)
        {
            let cert_bytes = ensure_trailing_newline(cert_pem.as_bytes());
            let key_bytes = ensure_trailing_newline(key_pem.expose_secret().as_bytes());
            let chain = CertificateDer::pem_slice_iter(&cert_bytes)
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("reading exec client certificate PEM")?;
            let leaf = chain
                .first()
                .context("exec client certificate chain is empty")?;
            let not_after: std::time::SystemTime = parse_certificate(leaf)?
                .validity()
                .not_after
                .to_datetime()
                .into();
            let not_after: Timestamp = not_after.try_into()?;

            let mut tls_config = config.clone();
            tls_config.auth_info = AuthInfo::default();
            tls_config.auth_info.client_certificate_data = Some(STANDARD.encode(&cert_bytes));
            tls_config.auth_info.client_key_data = Some(STANDARD.encode(&key_bytes).into());
            let tls = match tls_config.rustls_client_config() {
                Ok(tls) => tls,
                Err(error)
                    if matches!(
                        &error,
                        kube::Error::RustlsTls(kube::client::RustlsTlsError::InvalidPrivateKey(
                            rustls::Error::InvalidCertificate(_)
                        ))
                    ) =>
                {
                    return Err(error).context(
                        "unsupported certificate version; --allow-v1-client-cert supports static kubeconfig client certificates only",
                    );
                }
                Err(error) => return Err(error.into()),
            };
            expiration = Some(
                exec_result
                    .expiration
                    .map_or(not_after, |expiry| expiry.min(not_after)),
            );
            certificate = Some(leaf.to_vec());
            bearer_auth = KubeBearerAuth::unavailable(BearerAuthUnavailable::ClientCertificate);
            tls
        } else if let Some(token) = exec_result.token {
            let auth_handle = ExecTokenAuth::new(token, exec_result.expiration, exec.clone())?;
            bearer_auth = KubeBearerAuth(KubeBearerAuthKind::Exec {
                auth: auth_handle.clone(),
                command: crate::k8s::exec_command_line(exec),
            });
            exec_token = Some(ExecTokenLayer { auth: auth_handle });
            // Strip `exec` so static client certificates (including v1 with
            // consent) load cleanly without re-running the plugin or colliding
            // with exec certificate tracking.
            let mut tls_config = config.clone();
            tls_config.auth_info.exec = None;
            match tls_config.rustls_client_config() {
                Ok(tls) => tls,
                Err(error) => v1_config(&tls_config, allow_v1, error)?,
            }
        } else {
            return Err(ExecAuthError::EmptyStatus.into());
        }
    } else {
        let mut non_exec = config.clone();
        non_exec.auth_info.exec = None;
        normalize_oidc_issuer(&mut non_exec.auth_info);
        non_exec.auth_info.token = non_exec
            .auth_info
            .token
            .filter(|token| !token.expose_secret().is_empty());
        let auth_layer = non_exec.auth_layer()?.map(Arc::new);
        let has_basic =
            non_exec.auth_info.username.is_some() && non_exec.auth_info.password.is_some();
        bearer_auth = if let Some(provider) = non_exec.auth_info.auth_provider.as_ref() {
            if provider.name == "oidc" {
                match &auth_layer {
                    Some(layer) => KubeBearerAuth(KubeBearerAuthKind::Layer(Arc::clone(layer))),
                    None => KubeBearerAuth::unavailable(BearerAuthUnavailable::None),
                }
            } else {
                KubeBearerAuth::unavailable(BearerAuthUnavailable::UnsupportedAuthProvider)
            }
        } else if has_basic {
            KubeBearerAuth::unavailable(BearerAuthUnavailable::BasicAuth)
        } else if let Some(layer) = &auth_layer {
            KubeBearerAuth(KubeBearerAuthKind::Layer(Arc::clone(layer)))
        } else {
            KubeBearerAuth::unavailable(BearerAuthUnavailable::None)
        };
        auth = auth_layer.map(SharedAuthLayer);
        match non_exec.rustls_client_config() {
            Ok(tls) => tls,
            Err(error) => v1_config(&non_exec, allow_v1, error)?,
        }
    };

    let bearer_auth = if has_impersonation(&config.auth_info) {
        KubeBearerAuth::unavailable(BearerAuthUnavailable::Impersonation)
    } else if has_static_client_cert(&config.auth_info) {
        KubeBearerAuth::unavailable(BearerAuthUnavailable::ClientCertificate)
    } else {
        bearer_auth
    };

    if let Some(roots) = roots {
        crate::server_tls::install(&mut tls, roots)?;
    }
    if no_tls_resumption {
        tls.resumption = rustls::client::Resumption::disabled();
    }

    Ok((
        connect(config, tls, auth, exec_token, no_tls_resumption)?.with_valid_until(expiration),
        certificate,
        bearer_auth,
    ))
}

fn v1_config(config: &Config, allow_v1: bool, original_error: kube::Error) -> Result<ClientConfig> {
    if !matches!(
        &original_error,
        kube::Error::RustlsTls(kube::client::RustlsTlsError::InvalidPrivateKey(
            rustls::Error::InvalidCertificate(_)
        ))
    ) {
        return Err(original_error.into());
    }
    let Some(chain) = certificate_chain(config)? else {
        return Err(original_error.into());
    };
    let cert = parse_certificate(&chain[0])?;
    if cert.version() != X509Version::V1 {
        return Err(original_error.into());
    }
    ensure!(
        allow_v1,
        "client certificate is X.509 v1; use a v3 certificate or pass --allow-v1-client-cert for this run (see docs/debugging.md#x509-v1-client-certificates)"
    );
    legacy_config(config, chain)
}

const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_RETRIES: u32 = 3;

fn http_connector() -> HttpConnector {
    let mut connector = HttpConnector::new();
    connector.enforce_http(false);
    connector.set_keepalive(Some(KEEPALIVE_IDLE));
    connector.set_keepalive_interval(Some(KEEPALIVE_INTERVAL));
    connector.set_keepalive_retries(Some(KEEPALIVE_RETRIES));
    connector
}

fn https_proxy_connector(
    connector: HttpConnector,
    no_tls_resumption: bool,
) -> Result<HttpsConnector<HttpConnector>> {
    let mut proxy_tls = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .context("configuring TLS protocol versions for HTTPS proxy")?
    .with_native_roots()
    .context("loading system TLS roots for HTTPS proxy")?
    .with_no_client_auth();
    if no_tls_resumption {
        proxy_tls.resumption = rustls::client::Resumption::disabled();
    }
    Ok(HttpsConnectorBuilder::new()
        .with_tls_config(proxy_tls)
        .https_only()
        .enable_http1()
        .wrap_connector(connector))
}

fn connect(
    config: Config,
    tls: ClientConfig,
    auth: Option<SharedAuthLayer>,
    exec_token: Option<ExecTokenLayer>,
    no_tls_resumption: bool,
) -> Result<Builder> {
    let connector = http_connector();
    match config.proxy_url.as_ref() {
        None => transport(connector, config, tls, auth, exec_token),
        Some(proxy)
            if proxy.scheme_str().is_some_and(|s| {
                s.eq_ignore_ascii_case("socks5") || s.eq_ignore_ascii_case("socks5h")
            }) =>
        {
            let normalized = normalize_socks5_proxy(proxy)?;
            let connector = socks5_with_auth(proxy, SocksV5::new(normalized, connector))?;
            transport(connector, config, tls, auth, exec_token)
        }
        Some(proxy)
            if proxy
                .scheme_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("http")) =>
        {
            let clean = strip_userinfo(proxy)?;
            let connector = tunnel_with_auth(proxy, Tunnel::new(clean, connector))?;
            transport(connector, config, tls, auth, exec_token)
        }
        Some(proxy)
            if proxy
                .scheme_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("https")) =>
        {
            let clean = strip_userinfo(proxy)?;
            let connector = https_proxy_connector(connector, no_tls_resumption)?;
            let connector = tunnel_with_auth(proxy, Tunnel::new(clean, connector))?;
            transport(connector, config, tls, auth, exec_token)
        }
        Some(proxy) => bail!("unsupported proxy protocol: {:?}", proxy.scheme_str()),
    }
}

fn load(data: Option<&str>, path: Option<&str>) -> Result<Option<Vec<u8>>> {
    match (data, path) {
        (Some(data), _) => Ok(Some(
            STANDARD
                .decode(data)
                .context("decoding client credential data")?,
        )),
        (_, Some(path)) => Ok(Some(
            std::fs::read(path).context("reading client credential file")?,
        )),
        _ => Ok(None),
    }
}

fn certificate_chain(config: &Config) -> Result<Option<Vec<CertificateDer<'static>>>> {
    let auth = &config.auth_info;
    let Some(pem) = load(
        auth.client_certificate_data.as_deref(),
        auth.client_certificate.as_deref(),
    )?
    else {
        return Ok(None);
    };
    let chain = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .context("reading client certificate PEM")?;
    ensure!(!chain.is_empty(), "client certificate chain is empty");
    Ok(Some(chain))
}

fn parse_certificate(der: &[u8]) -> Result<X509Certificate<'_>> {
    let (rest, cert) = X509Certificate::from_der(der)
        .map_err(|_| anyhow::anyhow!("invalid client certificate DER"))?;
    ensure!(rest.is_empty(), "client certificate has trailing DER data");
    Ok(cert)
}

fn without_identity(config: &Config) -> Config {
    let mut config = config.clone();
    config.auth_info.client_certificate = None;
    config.auth_info.client_certificate_data = None;
    config.auth_info.client_key = None;
    config.auth_info.client_key_data = None;
    config.auth_info.exec = None;
    config
}

fn legacy_config(config: &Config, chain: Vec<CertificateDer<'static>>) -> Result<ClientConfig> {
    let cert = parse_certificate(&chain[0])?;
    ensure!(
        cert.version() == X509Version::V1,
        "compatibility requires an X.509 v1 client certificate"
    );
    ensure!(
        cert.extensions().is_empty() && cert.issuer_uid.is_none() && cert.subject_uid.is_none(),
        "invalid X.509 v1 client certificate: extensions or unique IDs are present"
    );
    for intermediate in &chain[1..] {
        parse_certificate(intermediate)?;
    }
    let auth = &config.auth_info;
    let pem = SecretSlice::from(
        load(
            auth.client_key_data.as_ref().map(|s| s.expose_secret()),
            auth.client_key.as_deref(),
        )?
        .context("client certificate has no private key")?,
    );
    let key = PrivateKeyDer::from_pem_slice(pem.expose_secret())
        .context("reading client private key PEM")?;
    let mut tls = without_identity(config).rustls_client_config()?;
    let key = tls
        .crypto_provider()
        .key_provider
        .load_private_key(key)
        .context("loading client private key")?;
    let public_key = key
        .public_key()
        .context("cannot check the client private key's public key")?;
    ensure!(
        public_key.as_ref() == cert.public_key().raw,
        "client certificate does not match its private key"
    );
    tls.client_auth_cert_resolver = Arc::new(SingleCertAndKey::from(CertifiedKey::new(chain, key)));
    Ok(tls)
}

fn https<H>(connector: H, config: &Config, tls: ClientConfig) -> Result<HttpsConnector<H>> {
    let mut builder = HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http();
    if let Some(name) = &config.tls_server_name {
        builder = builder.with_server_name_resolver(FixedServerNameResolver::new(
            name.clone().try_into().context("invalid TLS server name")?,
        ));
    }
    Ok(builder.enable_http1().wrap_connector(connector))
}

fn transport<H>(
    connector: H,
    config: Config,
    tls: ClientConfig,
    auth: Option<SharedAuthLayer>,
    exec_token: Option<ExecTokenLayer>,
) -> Result<Builder>
where
    H: 'static + Clone + Send + Sync + Service<Uri>,
    H::Response: 'static + Connection + Read + Write + Send + Unpin,
    H::Future: 'static + Send,
    H::Error: 'static + Send + Sync + std::error::Error,
{
    let mut connector = TimeoutConnector::new(https(connector, &config, tls)?);
    connector.set_connect_timeout(config.connect_timeout);
    connector.set_read_timeout(config.read_timeout);
    connector.set_write_timeout(config.write_timeout);
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector);
    let service = ServiceBuilder::new()
        .layer(config.base_uri_layer())
        .layer(
            DecompressionLayer::new()
                .no_br()
                .no_deflate()
                .no_zstd()
                .gzip(!config.disable_compression),
        )
        .option_layer(
            config
                .default_retry
                .then_some(RetryLayer::new(ConditionalRetryPolicy(
                    RetryPolicy::server_retry(),
                ))),
        )
        .option_layer(auth)
        .option_layer(exec_token)
        .layer(config.extra_headers_layer()?)
        .layer(TraceLayer::new_for_http())
        .map_err(BoxError::from)
        .service(client)
        .map_response_body(|body| {
            Box::new(http_body_util::BodyExt::map_err(body, BoxError::from)) as Box<DynBody>
        })
        .boxed();
    Ok(ClientBuilder::new(service, config.default_namespace))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{
        DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme,
        client::danger::HandshakeSignatureValid,
        pki_types::{SubjectPublicKeyInfoDer, UnixTime},
        server::danger::{ClientCertVerified, ClientCertVerifier},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        task::JoinHandle,
    };

    const PROXY: &[u8] = include_bytes!("../tests/fixtures/tls/proxy-ca.pem");
    const CA: &[u8] = include_bytes!("../tests/fixtures/tls/ca.pem");
    const CLIENT: &[u8] = include_bytes!("../tests/fixtures/tls/client-v1.pem");
    const CLIENT_V3: &[u8] = include_bytes!("../tests/fixtures/tls/client.pem");
    const KEY: &[u8] = include_bytes!("../tests/fixtures/tls/client.key");
    const SERVER: &[u8] = include_bytes!("../tests/fixtures/tls/server.pem");
    const EXPIRED: &[u8] = include_bytes!("../tests/fixtures/tls/server-expired.pem");
    const SERVER_KEY: &[u8] = include_bytes!("../tests/fixtures/tls/server.key");
    const CLIENT_P521: &[u8] = include_bytes!("../tests/fixtures/tls/client-p521.pem");
    const CLIENT_P521_KEY: &[u8] = include_bytes!("../tests/fixtures/tls/client-p521.key");

    #[cfg(unix)]
    #[tokio::test]
    async fn default_clients_probe_a_vanished_peer() {
        use std::os::fd::RawFd;

        fn option(fd: RawFd, level: i32, name: i32) -> i32 {
            let mut value: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let rc =
                unsafe { libc::getsockopt(fd, level, name, (&raw mut value).cast(), &raw mut len) };
            assert_eq!(rc, 0, "getsockopt failed");
            value
        }

        fn socket_bound_to(port: u16) -> RawFd {
            (0..4096)
                .find(|&fd| {
                    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
                    let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
                    let rc = unsafe { libc::getsockname(fd, (&raw mut addr).cast(), &raw mut len) };
                    rc == 0
                        && i32::from(addr.sin_family) == libc::AF_INET
                        && u16::from_be(addr.sin_port) == port
                })
                .expect("client socket not found")
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = crate::k8s::build_client(Config::new(url.parse().unwrap()), false, false)
            .await
            .unwrap();
        let request = tokio::spawn(async move { client.apiserver_version().await });
        let (_stream, peer) = listener.accept().await.unwrap();
        let fd = socket_bound_to(peer.port());
        #[cfg(target_vendor = "apple")]
        let idle = libc::TCP_KEEPALIVE;
        #[cfg(not(target_vendor = "apple"))]
        let idle = libc::TCP_KEEPIDLE;
        assert_ne!(option(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0);
        assert_eq!(option(fd, libc::IPPROTO_TCP, idle), 30);
        assert_eq!(option(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL), 10);
        assert_eq!(option(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT), 3);
        request.abort();
    }

    fn config() -> Config {
        let mut config = Config::new("https://127.0.0.1:6443/prefix".parse().unwrap());
        config.root_cert = Some(vec![CertificateDer::from_pem_slice(CA).unwrap().to_vec()]);
        config.tls_server_name = Some("localhost".into());
        config.auth_info.client_certificate_data = Some(STANDARD.encode(CLIENT));
        config.auth_info.client_key_data = Some(STANDARD.encode(KEY).into());
        config.default_namespace = "test-ns".into();
        config.default_retry = false;
        config
    }

    #[tokio::test]
    async fn v1_requires_consent_even_when_server_verification_is_disabled() {
        for insecure in [false, true] {
            let mut config = config();
            config.accept_invalid_certs = insecure;
            let error = client_builder(config, false, false)
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("client certificate is X.509 v1"), "{error}");
            assert!(error.contains("--allow-v1-client-cert"), "{error}");
        }
        assert!(client_builder(config(), true, false).await.is_ok());
    }

    #[tokio::test]
    async fn consent_does_not_allow_a_mismatched_or_invalid_key() {
        for key in [SERVER_KEY, b"invalid key"] {
            let mut config = config();
            config.auth_info.client_key_data = Some(STANDARD.encode(key).into());
            assert!(client_builder(config, true, false).await.is_err());
        }
        let mut config = config();
        config.auth_info.client_key_data = Some(STANDARD.encode(SERVER_KEY).into());
        let error = client_builder(config, true, false)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("does not match its private key"), "{error}");
    }

    #[tokio::test]
    async fn v3_uses_the_normal_path_with_or_without_consent() {
        for allow in [false, true] {
            let mut config = config();
            config.auth_info.client_certificate_data = Some(STANDARD.encode(CLIENT_V3));
            assert!(client_builder(config.clone(), allow, false).await.is_ok());
            config.auth_info.client_key_data = Some(STANDARD.encode(SERVER_KEY).into());
            assert!(client_builder(config, allow, false).await.is_err());
        }
    }

    #[tokio::test]
    async fn p521_client_keys_require_a_matching_certificate_with_any_tls_flags() {
        for insecure in [false, true] {
            for allow_v1 in [false, true] {
                let mut config = config();
                config.accept_invalid_certs = insecure;
                config.auth_info.client_certificate_data = Some(STANDARD.encode(CLIENT_P521));
                config.auth_info.client_key_data = Some(STANDARD.encode(CLIENT_P521_KEY).into());
                assert!(
                    client_builder(config.clone(), allow_v1, false)
                        .await
                        .is_ok()
                );
                config.auth_info.client_key_data = Some(STANDARD.encode(KEY).into());
                assert!(client_builder(config, allow_v1, false).await.is_err());
            }
        }
    }

    #[tokio::test]
    async fn consent_does_not_allow_v2_or_malformed_certificates() {
        let mut v2 = CertificateDer::from_pem_slice(CLIENT_V3).unwrap().to_vec();
        let version = v2.windows(5).position(|w| w == [0xa0, 3, 2, 1, 2]).unwrap();
        v2[version + 4] = 1;
        let pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            STANDARD.encode(v2)
        );
        for cert in [pem.as_bytes(), b"invalid certificate"] {
            let mut config = config();
            config.auth_info.client_certificate_data = Some(STANDARD.encode(cert));
            assert!(client_builder(config, true, false).await.is_err());
        }
    }

    #[tokio::test]
    async fn certificate_and_key_files_work_and_inline_data_takes_precedence() {
        let mut config = config();
        config.auth_info.client_certificate_data = None;
        config.auth_info.client_key_data = None;
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/");
        config.auth_info.client_certificate = Some(format!("{dir}client-v1.pem"));
        config.auth_info.client_key = Some(format!("{dir}client.key"));
        assert!(client_builder(config.clone(), true, false).await.is_ok());
        assert!(client_builder(config.clone(), false, false).await.is_err());
        config.auth_info.client_certificate = Some("/missing/certificate".into());
        config.auth_info.client_key = Some("/missing/key".into());
        config.auth_info.client_certificate_data = Some(STANDARD.encode(CLIENT));
        config.auth_info.client_key_data = Some(STANDARD.encode(KEY).into());
        assert!(client_builder(config, true, false).await.is_ok());
    }

    #[derive(Debug)]
    struct PinnedClient;

    impl ClientCertVerifier for PinnedClient {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }

        fn verify_client_cert(
            &self,
            cert: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            if [CLIENT, CLIENT_V3, CLIENT_P521, PROXY]
                .iter()
                .any(|pem| CertificateDer::from_pem_slice(pem).unwrap() == *cert)
            {
                Ok(ClientCertVerified::assertion())
            } else {
                Err(rustls::Error::General(
                    "unexpected test client certificate".into(),
                ))
            }
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            signature: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.verify_tls13_signature(message, cert, signature)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            signature: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            let cert = parse_certificate(cert).unwrap();
            rustls::crypto::verify_tls13_signature_with_raw_key(
                message,
                &SubjectPublicKeyInfoDer::from(cert.public_key().raw),
                signature,
                &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![
                SignatureScheme::RSA_PSS_SHA256,
                SignatureScheme::ECDSA_NISTP521_SHA512,
            ]
        }
    }

    fn test_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
        Arc::new(rustls::crypto::aws_lc_rs::default_provider())
    }

    fn test_server_config_builder(
        version: &'static rustls::SupportedProtocolVersion,
    ) -> rustls::ConfigBuilder<ServerConfig, rustls::WantsVerifier> {
        ServerConfig::builder_with_provider(test_crypto_provider())
            .with_protocol_versions(&[version])
            .unwrap()
    }

    async fn server(
        pem: &[u8],
        version: &'static rustls::SupportedProtocolVersion,
    ) -> (Uri, JoinHandle<Result<String>>) {
        server_with_auth(pem, version, true).await
    }

    async fn server_with_auth(
        pem: &[u8],
        version: &'static rustls::SupportedProtocolVersion,
        client_auth: bool,
    ) -> (Uri, JoinHandle<Result<String>>) {
        let builder = test_server_config_builder(version);
        let builder = if client_auth {
            builder.with_client_cert_verifier(Arc::new(PinnedClient))
        } else {
            builder.with_no_client_auth()
        };
        let tls = builder
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(pem).unwrap()],
                PrivateKeyDer::from_pem_slice(SERVER_KEY).unwrap(),
            )
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/prefix", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let mut stream = tokio_rustls::TlsAcceptor::from(Arc::new(tls))
                .accept(stream)
                .await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await?);
                ensure!(request.len() < 16384, "test request is too large");
            }
            let body = r#"{"major":"1","minor":"35","gitVersion":"v1.35.0","gitCommit":"test","gitTreeState":"clean","buildDate":"2026-01-01T00:00:00Z","goVersion":"go1.25","compiler":"gc","platform":"linux/amd64"}"#;
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
            stream.shutdown().await?;
            Ok(String::from_utf8(request)?)
        });
        (url, task)
    }

    #[tokio::test]
    async fn empty_inline_token_preserves_certificate_auth() {
        for client_pem in [CLIENT_V3, CLIENT] {
            for disabled in [false, true] {
                for token in [None, Some(""), Some("test-token")] {
                    let (url, task) = server(SERVER, &rustls::version::TLS13).await;
                    let mut config = config();
                    config.cluster_url = url;
                    config.auth_info.client_certificate_data = Some(STANDARD.encode(client_pem));
                    config.auth_info.token = token.map(Into::into);
                    let client = crate::k8s::build_client(config, client_pem == CLIENT, disabled)
                        .await
                        .unwrap();
                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        client.apiserver_version(),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    let request = task.await.unwrap().unwrap();
                    let authorization = request.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("authorization")
                            .then(|| value.trim())
                    });
                    assert_eq!(
                        authorization,
                        token
                            .filter(|token| !token.is_empty())
                            .map(|_| "Bearer test-token"),
                        "token: {token:?}, legacy certificate: {}, resumption disabled: {disabled}",
                        client_pem == CLIENT,
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn disabling_resumption_keeps_client_auth_on_new_connections() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            for (server_pem, ca, client_pem) in [
                (SERVER, CA, CLIENT_V3),
                (SERVER, CA, CLIENT),
                (PROXY, PROXY, CLIENT_V3),
            ] {
                for disabled in [false, true] {
                    let tls = test_server_config_builder(version)
                        .with_client_cert_verifier(Arc::new(PinnedClient))
                        .with_single_cert(
                            vec![CertificateDer::from_pem_slice(server_pem).unwrap()],
                            PrivateKeyDer::from_pem_slice(SERVER_KEY).unwrap(),
                        )
                        .unwrap();
                    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let mut config = config();
                    config.cluster_url = format!("https://{}", listener.local_addr().unwrap())
                        .parse()
                        .unwrap();
                    config.root_cert =
                        Some(vec![CertificateDer::from_pem_slice(ca).unwrap().to_vec()]);
                    config.auth_info.client_certificate_data = Some(STANDARD.encode(client_pem));
                    let task = tokio::spawn(async move {
                        let mut resumed = Vec::new();
                        for _ in 0..3 {
                            let (socket, _) = listener.accept().await.unwrap();
                            let mut stream = acceptor.accept(socket).await.unwrap();
                            let reused = stream.get_ref().1.handshake_kind()
                                == Some(rustls::HandshakeKind::Resumed);
                            resumed.push(reused);
                            let mut request = Vec::new();
                            while !request.ends_with(b"\r\n\r\n") {
                                request.push(stream.read_u8().await.unwrap());
                                assert!(request.len() < 16384);
                            }
                            let (status, body) = if reused {
                                (
                                    "401 Unauthorized",
                                    r#"{"kind":"Status","status":"Failure","reason":"Unauthorized","code":401}"#,
                                )
                            } else {
                                ("200 OK", "{}")
                            };
                            stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                            stream.shutdown().await.unwrap();
                        }
                        resumed
                    });
                    let client = crate::k8s::build_client(config, client_pem == CLIENT, disabled)
                        .await
                        .unwrap();
                    for attempt in 0..3 {
                        let request = Request::get("/version").body(Vec::new()).unwrap();
                        let result = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            client.request::<serde_json::Value>(request),
                        )
                        .await
                        .unwrap();
                        if disabled || attempt == 0 {
                            assert!(result.is_ok(), "{result:?}");
                        } else {
                            assert!(
                                matches!(result, Err(kube::Error::Api(status)) if status.code == 401)
                            );
                        }
                    }
                    assert_eq!(task.await.unwrap(), vec![false, !disabled, !disabled]);
                }
            }
        }
    }

    #[tokio::test]
    async fn x25519_only_tls13_server_interoperates_with_and_without_resumption() {
        for disabled in [false, true] {
            let mut provider = rustls::crypto::aws_lc_rs::default_provider();
            provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
            let tls = ServerConfig::builder_with_provider(Arc::new(provider))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from_pem_slice(SERVER).unwrap()],
                    PrivateKeyDer::from_pem_slice(SERVER_KEY).unwrap(),
                )
                .unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut config = without_identity(&config());
            config.cluster_url = format!("https://{}", listener.local_addr().unwrap())
                .parse()
                .unwrap();
            let task = tokio::spawn(async move {
                let mut handshakes = Vec::new();
                for _ in 0..2 {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut stream = acceptor.accept(socket).await.unwrap();
                    handshakes.push(stream.get_ref().1.handshake_kind());
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(stream.read_u8().await.unwrap());
                        assert!(request.len() < 16384);
                    }
                    let body = r#"{"major":"1","minor":"35","gitVersion":"v1.35.0","gitCommit":"test","gitTreeState":"clean","buildDate":"2026-01-01T00:00:00Z","goVersion":"go1.25","compiler":"gc","platform":"linux/amd64"}"#;
                    stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                    stream.shutdown().await.unwrap();
                }
                handshakes
            });
            let client = crate::k8s::build_client(config, false, disabled)
                .await
                .unwrap();
            for _ in 0..2 {
                let version = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.apiserver_version(),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(version.git_version, "v1.35.0");
            }
            let handshakes = task.await.unwrap();
            assert_eq!(
                handshakes[0],
                Some(rustls::HandshakeKind::FullWithHelloRetryRequest),
                "disabled={disabled}: {handshakes:?}"
            );
            if disabled {
                assert_eq!(
                    handshakes[1],
                    Some(rustls::HandshakeKind::FullWithHelloRetryRequest),
                    "disabled={disabled}: {handshakes:?}"
                );
            } else {
                assert!(
                    matches!(
                        handshakes[1],
                        Some(rustls::HandshakeKind::Resumed | rustls::HandshakeKind::Full)
                    ),
                    "disabled={disabled}: {handshakes:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn v1_and_v3_authenticate_with_tls12_and_tls13() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            for pem in [CLIENT, CLIENT_V3] {
                let (url, task) = server(SERVER, version).await;
                let mut config = config();
                config.cluster_url = url;
                config.auth_info.client_certificate_data = Some(STANDARD.encode(pem));
                config.auth_info.impersonate = Some("test-user".into());
                let client = crate::k8s::build_client(config, true, false).await.unwrap();
                assert_eq!(client.default_namespace(), "test-ns");
                let info = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.apiserver_version(),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(info.git_version, "v1.35.0");
                let request = task.await.unwrap().unwrap();
                assert!(request.starts_with("GET /prefix/version "), "{request}");
                assert!(request.contains("impersonate-user: test-user"), "{request}");
            }
        }
    }

    #[tokio::test]
    async fn p521_authenticates_with_tls12_and_tls13_without_tls_flags() {
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let (url, task) = server(SERVER, version).await;
            let mut config = config();
            config.cluster_url = url;
            config.auth_info.client_certificate_data = Some(STANDARD.encode(CLIENT_P521));
            config.auth_info.client_key_data = Some(STANDARD.encode(CLIENT_P521_KEY).into());
            let client = crate::k8s::build_client(config, false, false)
                .await
                .unwrap();
            let info = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.apiserver_version(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(info.git_version, "v1.35.0");
            let request = task.await.unwrap().unwrap();
            assert!(request.starts_with("GET /prefix/version "), "{request}");
        }
    }

    #[tokio::test]
    async fn configured_ca_connects_with_v1_v3_and_ca_client_certificates() {
        for protocol in [&rustls::version::TLS12, &rustls::version::TLS13] {
            for (pem, key) in [(CLIENT, KEY), (CLIENT_V3, KEY), (PROXY, SERVER_KEY)] {
                let (url, task) = server(PROXY, protocol).await;
                let mut config = config();
                config.cluster_url = url;
                config.root_cert = Some(vec![
                    CertificateDer::from_pem_slice(PROXY).unwrap().to_vec(),
                ]);
                config.auth_info.client_certificate_data = Some(STANDARD.encode(pem));
                config.auth_info.client_key_data = Some(STANDARD.encode(key).into());
                let client = crate::k8s::build_client(config, pem == CLIENT, false)
                    .await
                    .unwrap();
                let info = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.apiserver_version(),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(info.git_version, "v1.35.0");
                task.await.unwrap().unwrap();
            }
        }
    }

    #[tokio::test]
    async fn configured_ca_loads_from_kubeconfig_file_and_data() {
        for inline in [false, true] {
            let (url, task) = server(PROXY, &rustls::version::TLS13).await;
            let mut cluster =
                serde_json::json!({"server": url.to_string(), "tls-server-name": "localhost"});
            if inline {
                cluster["certificate-authority-data"] = STANDARD.encode(PROXY).into();
            } else {
                cluster["certificate-authority"] = concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/tls/proxy-ca.pem"
                )
                .into();
            }
            let document = serde_json::json!({
                "apiVersion": "v1", "kind": "Config", "current-context": "proxy",
                "clusters": [{"name": "proxy", "cluster": cluster}],
                "contexts": [{"name": "proxy", "context": {"cluster": "proxy", "user": "proxy"}}],
                "users": [{"name": "proxy", "user": {
                    "client-certificate-data": STANDARD.encode(CLIENT_V3),
                    "client-key-data": STANDARD.encode(KEY)
                }}]
            });
            let kubeconfig = kube::config::Kubeconfig::from_yaml(&document.to_string()).unwrap();
            let config = Config::from_custom_kubeconfig(kubeconfig, &Default::default())
                .await
                .unwrap();
            let client = crate::k8s::build_client(config, false, false)
                .await
                .unwrap();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.apiserver_version(),
            )
            .await
            .unwrap()
            .unwrap();
            task.await.unwrap().unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pinned_leaf_connects_with_static_and_exec_tokens() {
        for protocol in [&rustls::version::TLS12, &rustls::version::TLS13] {
            for exec in [false, true] {
                let (url, task) = server_with_auth(SERVER, protocol, false).await;
                let mut config = without_identity(&config());
                config.cluster_url = url;
                config.root_cert = Some(vec![
                    CertificateDer::from_pem_slice(SERVER).unwrap().to_vec(),
                ]);
                if exec {
                    let credential = serde_json::json!({
                        "apiVersion": "client.authentication.k8s.io/v1", "kind": "ExecCredential",
                        "status": {"token": "test-token", "expirationTimestamp": "2099-01-01T00:00:00Z"}
                    }).to_string();
                    config.auth_info.exec = Some(
                        serde_json::from_value(serde_json::json!({
                            "apiVersion": "client.authentication.k8s.io/v1", "command": "sh",
                            "args": ["-c", "printf '%s' \"$1\"", "sofka-exec-test", credential],
                            "interactiveMode": "Never"
                        }))
                        .unwrap(),
                    );
                } else {
                    config.auth_info.token = Some("test-token".into());
                }
                let client = crate::k8s::build_client(config, false, false)
                    .await
                    .unwrap();
                assert!(client.valid_until().is_none());
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.apiserver_version(),
                )
                .await
                .unwrap()
                .unwrap();
                let request = task.await.unwrap().unwrap();
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains("authorization: bearer test-token"),
                    "{request}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_credentials_keep_standard_resolution_and_expiration() {
        for (disabled, pinned, status_expiry, expected_expiry) in [
            (
                false,
                false,
                Some("2098-01-01T00:00:00Z"),
                "2098-01-01T00:00:00Z",
            ),
            (
                true,
                false,
                Some("2098-01-01T00:00:00Z"),
                "2098-01-01T00:00:00Z",
            ),
            (
                false,
                true,
                Some("2125-01-01T00:00:00Z"),
                "2120-01-01T00:00:00Z",
            ),
            (false, true, None, "2120-01-01T00:00:00Z"),
        ] {
            let (url, task) = server(SERVER, &rustls::version::TLS13).await;
            let directory = std::env::temp_dir().join(format!(
                "sofka-exec-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&directory).unwrap();
            let counter = directory.join("count");
            let credential = serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1", "kind": "ExecCredential",
                "status": {
                    "expirationTimestamp": status_expiry,
                    "clientCertificateData": std::str::from_utf8(CLIENT_V3).unwrap(),
                    "clientKeyData": std::str::from_utf8(KEY).unwrap()
                }
            })
            .to_string();
            let mut config = without_identity(&config());
            config.cluster_url = url;
            if pinned {
                config.root_cert = Some(vec![
                    CertificateDer::from_pem_slice(SERVER).unwrap().to_vec(),
                ]);
            }
            config.auth_info.exec = Some(
                serde_json::from_value(serde_json::json!({
                    "apiVersion": "client.authentication.k8s.io/v1", "command": "sh",
                    "args": ["-c", r#"
set -eu
count=0
if test -f "$1"; then read -r count < "$1"; fi
count=$((count + 1))
printf '%s\n' "$count" > "$1"
printf '%s' "$SOFKA_TEST_EXEC_CREDENTIAL"
"#, "sofka-exec-test", counter.to_str().unwrap()],
                    "interactiveMode": "Never",
                    "env": [
                        {"name": "SOFKA_TEST_EXEC_CREDENTIAL", "value": credential}
                    ]
                }))
                .unwrap(),
            );
            let result = crate::k8s::build_exec_client(config, false, disabled).await;
            let count = std::fs::read_to_string(&counter).unwrap();
            std::fs::remove_dir_all(&directory).unwrap();
            let built = result.unwrap();
            assert!(built.has_certificate());
            let client = built.client;
            assert_eq!(count.trim(), "1");
            assert_eq!(client.valid_until().unwrap().to_string(), expected_expiry);
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.apiserver_version(),
            )
            .await
            .unwrap()
            .unwrap();
            task.await.unwrap().unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_tokens_run_the_plugin_once() {
        let directory = std::env::temp_dir().join(format!(
            "sofka-exec-token-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let counter = directory.join("count");
        let mut config = Config::new("https://127.0.0.1:6443".parse().unwrap());
        config.auth_info.exec = Some(
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1", "command": "sh",
                "args": ["-c", r#"
count=0
if test -f "$1"; then read -r count < "$1"; fi
printf '%s\n' "$((count + 1))" > "$1"
printf '%s' '{"apiVersion":"client.authentication.k8s.io/v1","kind":"ExecCredential","status":{"token":"t"}}'
"#, "sofka-exec-test", counter.to_str().unwrap()],
                "interactiveMode": "Never"
            }))
            .unwrap(),
        );
        let result = crate::k8s::build_exec_client(config, false, false).await;
        let count = std::fs::read_to_string(&counter).unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        let built = result.unwrap();
        assert!(built.client.valid_until().is_none());
        assert!(!built.has_certificate());
        assert_eq!(count.trim(), "1");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_empty_status_fails_the_build() {
        let mut config = without_identity(&config());
        config.auth_info.exec = Some(
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1", "command": "sh",
                "args": ["-c", r#"printf '{"apiVersion":"client.authentication.k8s.io/v1","kind":"ExecCredential","status":{}}'"#],
                "interactiveMode": "Never"
            }))
            .unwrap(),
        );
        let error = crate::k8s::build_exec_client(config, false, false)
            .await
            .err()
            .expect("empty exec status must fail");
        assert_eq!(
            error.to_string(),
            "Authentication command failed. Log in with your credential provider, then retry."
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn static_client_cert_and_exec_token_do_not_collide() {
        for client_pem in [CLIENT_V3, CLIENT] {
            let (url, task) = server(SERVER, &rustls::version::TLS13).await;
            let mut config = config();
            config.cluster_url = url;
            config.auth_info.client_certificate_data = Some(STANDARD.encode(client_pem));
            config.auth_info.client_key_data = Some(STANDARD.encode(KEY).into());
            config.auth_info.exec = Some(
                serde_json::from_value(serde_json::json!({
                    "apiVersion": "client.authentication.k8s.io/v1", "command": "sh",
                    "args": ["-c", r#"printf '{"apiVersion":"client.authentication.k8s.io/v1","kind":"ExecCredential","status":{"token":"combo-token","expirationTimestamp":"2099-01-01T00:00:00Z"}}'"#],
                    "interactiveMode": "Never"
                }))
                .unwrap(),
            );
            let built = crate::k8s::build_exec_client(config, client_pem == CLIENT, false)
                .await
                .unwrap();
            assert!(built.client.valid_until().is_none());
            assert!(!built.has_certificate());
            tokio::time::timeout(Duration::from_secs(5), built.client.apiserver_version())
                .await
                .unwrap()
                .unwrap();
            let request = task.await.unwrap().unwrap();
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer combo-token"),
                "{request}"
            );
        }
    }

    #[tokio::test]
    async fn configured_certificate_requires_the_server_private_key_in_tls12_and_tls13() {
        for (protocol, pem) in [
            (&rustls::version::TLS12, PROXY),
            (&rustls::version::TLS13, PROXY),
            (&rustls::version::TLS12, SERVER),
            (&rustls::version::TLS13, SERVER),
        ] {
            let provider = test_crypto_provider();
            let wrong_key = provider
                .key_provider
                .load_private_key(PrivateKeyDer::from_pem_slice(KEY).unwrap())
                .unwrap();
            let cert = CertifiedKey::new(
                vec![CertificateDer::from_pem_slice(pem).unwrap()],
                wrong_key,
            );
            let tls = ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[protocol])
                .unwrap()
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(SingleCertAndKey::from(cert)));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut config = without_identity(&config());
            config.cluster_url = format!("https://{}", listener.local_addr().unwrap())
                .parse()
                .unwrap();
            config.root_cert = Some(vec![CertificateDer::from_pem_slice(pem).unwrap().to_vec()]);
            let task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                tokio_rustls::TlsAcceptor::from(Arc::new(tls))
                    .accept(stream)
                    .await
            });
            let client = crate::k8s::build_client(config, false, false)
                .await
                .unwrap();
            let error = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.apiserver_version(),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert!(format!("{error:?}").contains("BadSignature"), "{error:?}");
            assert!(task.await.unwrap().is_err());
        }
    }

    #[tokio::test]
    async fn consent_preserves_server_trust_hostname_and_expiry_checks() {
        for disabled in [false, true] {
            for failure in ["trust", "hostname", "expiry"] {
                let pem = if failure == "expiry" { EXPIRED } else { SERVER };
                let (url, task) = server(pem, &rustls::version::TLS13).await;
                let mut config = config();
                config.cluster_url = url;
                match failure {
                    "trust" => config.root_cert = Some(vec![]),
                    "hostname" => config.tls_server_name = Some("wrong.example".into()),
                    _ => {}
                }
                let client = crate::k8s::build_client(config, true, disabled)
                    .await
                    .unwrap();
                let error = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.apiserver_version(),
                )
                .await
                .unwrap()
                .unwrap_err();
                let error = format!("{:#}", anyhow::Error::new(error));
                let expected = match failure {
                    "trust" => "UnknownIssuer",
                    "hostname" => "not valid for name",
                    _ => "expired",
                };
                assert!(error.contains(expected), "{failure}: {error}");
                assert!(task.await.unwrap().is_err());
            }
        }
    }
    #[tokio::test]
    async fn client_certificates_work_through_http_and_socks5_proxies() {
        for (server_pem, client_pem, client_key, ca) in
            [(SERVER, CLIENT, KEY, CA), (PROXY, PROXY, SERVER_KEY, PROXY)]
        {
            for scheme in ["http", "socks5"] {
                let (url, server_task) = server(server_pem, &rustls::version::TLS13).await;
                let destination = url.authority().unwrap().to_string();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let proxy_url = format!("{scheme}://{}", listener.local_addr().unwrap())
                    .parse()
                    .unwrap();
                let proxy_task = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    if scheme == "http" {
                        let mut request = Vec::new();
                        while !request.ends_with(b"\r\n\r\n") {
                            request.push(stream.read_u8().await.unwrap());
                        }
                        let request = String::from_utf8(request).unwrap();
                        assert!(
                            request.starts_with(&format!("CONNECT {destination} ")),
                            "{request}"
                        );
                        stream
                            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                            .await
                            .unwrap();
                    } else {
                        assert_eq!(stream.read_u8().await.unwrap(), 5);
                        let count = stream.read_u8().await.unwrap();
                        let mut methods = vec![0; count as usize];
                        stream.read_exact(&mut methods).await.unwrap();
                        assert!(methods.contains(&0));
                        stream.write_all(&[5, 0]).await.unwrap();
                        let mut header = [0; 4];
                        stream.read_exact(&mut header).await.unwrap();
                        assert_eq!(&header[..3], &[5, 1, 0]);
                        let length = match header[3] {
                            1 => 4,
                            3 => stream.read_u8().await.unwrap() as usize,
                            4 => 16,
                            other => panic!("unexpected SOCKS address type: {other}"),
                        };
                        let mut address = vec![0; length + 2];
                        stream.read_exact(&mut address).await.unwrap();
                        stream
                            .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                            .await
                            .unwrap();
                    }
                    let mut upstream = tokio::net::TcpStream::connect(destination).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
                });
                let mut config = config();
                config.cluster_url = url;
                config.proxy_url = Some(proxy_url);
                config.root_cert = Some(vec![CertificateDer::from_pem_slice(ca).unwrap().to_vec()]);
                config.auth_info.client_certificate_data = Some(STANDARD.encode(client_pem));
                config.auth_info.client_key_data = Some(STANDARD.encode(client_key).into());
                let client = crate::k8s::build_client(config, true, false).await.unwrap();
                let version = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.apiserver_version(),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(version.git_version, "v1.35.0");
                server_task.await.unwrap().unwrap();
                proxy_task.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn http_proxy_receives_percent_decoded_basic_credentials() {
        for (userinfo, credentials) in [
            ("u%40corp:p%40ss", "u@corp:p@ss"),
            ("user:p%3Aa%25ss", "user:p:a%ss"),
            ("user:pass", "user:pass"),
        ] {
            let (url, server_task) = server(SERVER, &rustls::version::TLS13).await;
            let destination = url.authority().unwrap().to_string();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_url = format!("http://{userinfo}@{}", listener.local_addr().unwrap())
                .parse()
                .unwrap();
            let expected = format!("Basic {}", STANDARD.encode(credentials));
            let accepted = expected.clone();
            let proxy_task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                    assert!(request.len() < 16384);
                }
                let request = String::from_utf8(request).unwrap();
                let auth = request.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("proxy-authorization")
                        .then(|| value.trim().to_owned())
                });
                if auth.as_deref() != Some(accepted.as_str()) {
                    let _ = stream
                        .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                        .await;
                    return auth;
                }
                stream
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .unwrap();
                let mut upstream = tokio::net::TcpStream::connect(destination).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
                auth
            });
            let mut config = config();
            config.cluster_url = url;
            config.proxy_url = Some(proxy_url);
            let client = crate::k8s::build_client(config, true, false).await.unwrap();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.apiserver_version(),
            )
            .await
            .unwrap();
            let auth = proxy_task.await.unwrap();
            assert_eq!(
                auth.as_deref(),
                Some(expected.as_str()),
                "{userinfo}: {credentials}"
            );
            assert_eq!(result.unwrap().git_version, "v1.35.0", "{userinfo}");
            server_task.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn socks5_and_socks5h_proxies_send_percent_decoded_credentials() {
        for scheme in ["socks5", "socks5h"] {
            for (userinfo, want_user, want_pass) in [
                ("u%3A1:p%402", "u:1", "p@2"),
                ("user:p%25ss", "user", "p%ss"),
            ] {
                let (url, server_task) = server(SERVER, &rustls::version::TLS13).await;
                let destination = url.authority().unwrap().to_string();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let proxy_url = format!("{scheme}://{userinfo}@{}", listener.local_addr().unwrap())
                    .parse()
                    .unwrap();
                let proxy_task = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    assert_eq!(stream.read_u8().await.unwrap(), 5);
                    let count = stream.read_u8().await.unwrap();
                    let mut methods = vec![0; count as usize];
                    stream.read_exact(&mut methods).await.unwrap();
                    assert!(
                        methods.contains(&2),
                        "expected RFC 1929 username/password auth method (2), got {methods:?}"
                    );
                    stream.write_all(&[5, 2]).await.unwrap();
                    assert_eq!(stream.read_u8().await.unwrap(), 1);
                    let ulen = stream.read_u8().await.unwrap() as usize;
                    let mut user = vec![0; ulen];
                    stream.read_exact(&mut user).await.unwrap();
                    let plen = stream.read_u8().await.unwrap() as usize;
                    let mut pass = vec![0; plen];
                    stream.read_exact(&mut pass).await.unwrap();
                    stream.write_all(&[1, 0]).await.unwrap();

                    let mut header = [0; 4];
                    stream.read_exact(&mut header).await.unwrap();
                    assert_eq!(&header[..3], &[5, 1, 0]);
                    let length = match header[3] {
                        1 => 4,
                        3 => stream.read_u8().await.unwrap() as usize,
                        4 => 16,
                        other => panic!("unexpected SOCKS address type: {other}"),
                    };
                    let mut address = vec![0; length + 2];
                    stream.read_exact(&mut address).await.unwrap();
                    stream
                        .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                        .await
                        .unwrap();
                    let mut upstream = tokio::net::TcpStream::connect(destination).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
                    (
                        String::from_utf8(user).unwrap(),
                        String::from_utf8(pass).unwrap(),
                    )
                });

                let mut config = config();
                config.cluster_url = url;
                config.proxy_url = Some(proxy_url);
                let client = crate::k8s::build_client(config, true, false).await.unwrap();
                let version = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.apiserver_version(),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(version.git_version, "v1.35.0");
                let (got_user, got_pass) = proxy_task.await.unwrap();
                assert_eq!(got_user, want_user);
                assert_eq!(got_pass, want_pass);
                server_task.await.unwrap().unwrap();
            }
        }
    }

    #[test]
    fn socks5_proxy_normalization_defaults_port_1080_and_handles_ipv6_and_case() {
        let cases = [
            (
                "socks5://proxy.example",
                "socks5",
                "proxy.example:1080",
                1080,
                None,
            ),
            ("socks5://127.0.0.1", "socks5", "127.0.0.1:1080", 1080, None),
            ("socks5://[::1]", "socks5", "[::1]:1080", 1080, None),
            (
                "SOCKS5H://proxy.example",
                "socks5h",
                "proxy.example:1080",
                1080,
                None,
            ),
            (
                "SOCKS5H://user:pass@[::1]",
                "socks5h",
                "[::1]:1080",
                1080,
                Some(("user", "pass")),
            ),
            (
                "socks5://user:pass@[::1]:9050",
                "socks5",
                "[::1]:9050",
                9050,
                Some(("user", "pass")),
            ),
            (
                "socks5://user@127.0.0.1:1081",
                "socks5",
                "127.0.0.1:1081",
                1081,
                Some(("user", "")),
            ),
            (
                "socks5://user:@127.0.0.1:1081",
                "socks5",
                "127.0.0.1:1081",
                1081,
                Some(("user", "")),
            ),
            (
                "socks5://127.0.0.1:1081",
                "socks5",
                "127.0.0.1:1081",
                1081,
                None,
            ),
        ];
        for (raw, want_scheme, want_authority, want_port, want_creds) in cases {
            let uri: Uri = raw.parse().unwrap();
            let normalized = normalize_socks5_proxy(&uri).unwrap();
            assert_eq!(normalized.scheme_str(), Some(want_scheme), "{raw}");
            assert_eq!(
                normalized.authority().map(|a| a.as_str()),
                Some(want_authority),
                "{raw}"
            );
            assert_eq!(normalized.port_u16(), Some(want_port), "{raw}");
            let creds = socks5_credentials(&uri).unwrap();
            assert_eq!(
                creds.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
                want_creds,
                "{raw}"
            );
        }

        let missing_host = Uri::from_static("/no-host");
        assert!(
            normalize_socks5_proxy(&missing_host)
                .unwrap_err()
                .to_string()
                .contains("missing a host")
        );
    }

    #[tokio::test]
    async fn socks5_supports_uppercase_scheme_empty_password_no_auth_and_ipv6_proxy() {
        async fn run_case(
            bind_addr: &str,
            format_url: impl FnOnce(u16) -> String,
            expect_auth: Option<(&'static str, &'static str)>,
        ) {
            let listener = match TcpListener::bind(bind_addr).await {
                Ok(listener) => listener,
                Err(_) if bind_addr.starts_with('[') => return,
                Err(err) => panic!("bind {bind_addr}: {err}"),
            };
            let port = listener.local_addr().unwrap().port();
            let proxy_url: Uri = format_url(port).parse().unwrap();
            let (url, server_task) = server(SERVER, &rustls::version::TLS13).await;
            let destination = url.authority().unwrap().to_string();

            let proxy_task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert_eq!(stream.read_u8().await.unwrap(), 5);
                let count = stream.read_u8().await.unwrap();
                let mut methods = vec![0; count as usize];
                stream.read_exact(&mut methods).await.unwrap();
                let got_auth = if expect_auth.is_some() {
                    assert!(
                        methods.contains(&2),
                        "expected auth method 2, got {methods:?}"
                    );
                    stream.write_all(&[5, 2]).await.unwrap();
                    assert_eq!(stream.read_u8().await.unwrap(), 1);
                    let ulen = stream.read_u8().await.unwrap() as usize;
                    let mut user = vec![0; ulen];
                    stream.read_exact(&mut user).await.unwrap();
                    let plen = stream.read_u8().await.unwrap() as usize;
                    let mut pass = vec![0; plen];
                    stream.read_exact(&mut pass).await.unwrap();
                    stream.write_all(&[1, 0]).await.unwrap();
                    Some((
                        String::from_utf8(user).unwrap(),
                        String::from_utf8(pass).unwrap(),
                    ))
                } else {
                    assert!(
                        methods.contains(&0) && !methods.contains(&2),
                        "expected no-auth method 0 only, got {methods:?}"
                    );
                    stream.write_all(&[5, 0]).await.unwrap();
                    None
                };

                let mut header = [0; 4];
                stream.read_exact(&mut header).await.unwrap();
                assert_eq!(&header[..3], &[5, 1, 0]);
                let length = match header[3] {
                    1 => 4,
                    3 => stream.read_u8().await.unwrap() as usize,
                    4 => 16,
                    other => panic!("unexpected SOCKS address type: {other}"),
                };
                let mut address = vec![0; length + 2];
                stream.read_exact(&mut address).await.unwrap();
                stream
                    .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                    .await
                    .unwrap();
                let mut upstream = tokio::net::TcpStream::connect(destination).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
                got_auth
            });

            let mut config = config();
            config.cluster_url = url;
            config.proxy_url = Some(proxy_url);
            let client = crate::k8s::build_client(config, true, false).await.unwrap();
            let version = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.apiserver_version(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(version.git_version, "v1.35.0");
            let got_auth = proxy_task.await.unwrap();
            assert_eq!(
                got_auth.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
                expect_auth
            );
            server_task.await.unwrap().unwrap();
        }

        run_case(
            "127.0.0.1:0",
            |p| format!("SOCKS5H://alice:secret@127.0.0.1:{p}"),
            Some(("alice", "secret")),
        )
        .await;
        run_case(
            "127.0.0.1:0",
            |p| format!("socks5://user@127.0.0.1:{p}"),
            Some(("user", "")),
        )
        .await;
        run_case(
            "127.0.0.1:0",
            |p| format!("socks5://user:@127.0.0.1:{p}"),
            Some(("user", "")),
        )
        .await;
        run_case("127.0.0.1:0", |p| format!("socks5://127.0.0.1:{p}"), None).await;
        run_case(
            "[::1]:0",
            |p| format!("socks5://user:pass@[::1]:{p}"),
            Some(("user", "pass")),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn https_proxy_does_not_receive_the_cluster_client_certificate() {
        const CHILD: &str = "SOFKA_TEST_HTTPS_PROXY_NO_CLIENT_CERT";
        if std::env::var_os(CHILD).is_none() {
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "legacy_tls::tests::https_proxy_does_not_receive_the_cluster_client_certificate",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(
                    "SSL_CERT_FILE",
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/ca.pem"),
                )
                .env_remove("SSL_CERT_DIR")
                .kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(30), command.output())
                .await
                .expect("HTTPS proxy child test timeout")
                .expect("run HTTPS proxy child test");
            assert!(
                output.status.success(),
                "HTTPS proxy child test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            for (client_pem, exec) in [(CLIENT, false), (CLIENT_V3, false), (CLIENT_V3, true)] {
                let (url, server_task) = server(SERVER, version).await;
                let destination = url.authority().unwrap().to_string();
                let mut roots = rustls::RootCertStore::empty();
                roots
                    .add(CertificateDer::from_pem_slice(CA).unwrap())
                    .unwrap();
                let provider = test_crypto_provider();
                let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                    Arc::new(roots),
                    Arc::clone(&provider),
                )
                .allow_unauthenticated()
                .build()
                .unwrap();
                let tls = ServerConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[version])
                    .unwrap()
                    .with_client_cert_verifier(verifier)
                    .with_single_cert(
                        vec![CertificateDer::from_pem_slice(SERVER).unwrap()],
                        PrivateKeyDer::from_pem_slice(SERVER_KEY).unwrap(),
                    )
                    .unwrap();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let proxy_url = format!(
                    "https://localhost:{}",
                    listener.local_addr().unwrap().port()
                )
                .parse()
                .unwrap();
                let proxy_task = tokio::spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = tokio_rustls::TlsAcceptor::from(Arc::new(tls))
                        .accept(stream)
                        .await
                        .unwrap();
                    assert!(
                        stream.get_ref().1.peer_certificates().is_none(),
                        "proxy received the cluster certificate; exec: {exec}"
                    );
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(stream.read_u8().await.unwrap());
                        assert!(request.len() < 16384);
                    }
                    let request = String::from_utf8(request).unwrap();
                    assert!(request.starts_with(&format!("CONNECT {destination} ")));
                    stream
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await
                        .unwrap();
                    let mut upstream = tokio::net::TcpStream::connect(destination).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
                });
                let mut config = config();
                config.cluster_url = url;
                config.proxy_url = Some(proxy_url);
                config.auth_info.client_certificate_data = Some(STANDARD.encode(client_pem));
                if exec {
                    let credential = serde_json::json!({
                        "apiVersion": "client.authentication.k8s.io/v1", "kind": "ExecCredential",
                        "status": {
                            "clientCertificateData": std::str::from_utf8(CLIENT_V3).unwrap(),
                            "clientKeyData": std::str::from_utf8(KEY).unwrap()
                        }
                    });
                    config.auth_info.exec = Some(
                        serde_json::from_value(serde_json::json!({
                            "apiVersion": "client.authentication.k8s.io/v1", "command": "sh",
                            "args": ["-c", "printf '%s' \"$SOFKA_TEST_EXEC_CREDENTIAL\""],
                            "interactiveMode": "Never",
                            "env": [{"name": "SOFKA_TEST_EXEC_CREDENTIAL", "value": credential.to_string()}]
                        }))
                        .unwrap(),
                    );
                }
                let client = crate::k8s::build_client(config, client_pem == CLIENT, false)
                    .await
                    .unwrap();
                let version =
                    tokio::time::timeout(Duration::from_secs(5), client.apiserver_version())
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(version.git_version, "v1.35.0");
                server_task.await.unwrap().unwrap();
                proxy_task.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn https_proxy_does_not_inherit_cluster_root_cert_or_accept_invalid_certs() {
        for accept_invalid_certs in [false, true] {
            let tls = test_server_config_builder(&rustls::version::TLS13)
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from_pem_slice(SERVER).unwrap()],
                    PrivateKeyDer::from_pem_slice(SERVER_KEY).unwrap(),
                )
                .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_url = format!(
                "https://localhost:{}",
                listener.local_addr().unwrap().port()
            )
            .parse()
            .unwrap();
            let proxy_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                tokio_rustls::TlsAcceptor::from(Arc::new(tls))
                    .accept(stream)
                    .await
            });
            let mut config = without_identity(&config());
            config.cluster_url = "https://127.0.0.1:1".parse().unwrap();
            config.proxy_url = Some(proxy_url);
            config.root_cert = Some(vec![CertificateDer::from_pem_slice(CA).unwrap().to_vec()]);
            config.accept_invalid_certs = accept_invalid_certs;
            let client = crate::k8s::build_client(config, false, false)
                .await
                .unwrap();
            let err = tokio::time::timeout(Duration::from_secs(5), client.apiserver_version())
                .await
                .unwrap()
                .unwrap_err();
            let msg = format!("{:#}", anyhow::Error::new(err));
            assert!(
                msg.contains("UnknownIssuer"),
                "accept_invalid_certs={accept_invalid_certs}: {msg}"
            );
            assert!(proxy_task.await.unwrap().is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn https_proxy_respects_no_tls_resumption() {
        const CHILD: &str = "SOFKA_TEST_HTTPS_PROXY_RESUMPTION";
        if std::env::var_os(CHILD).is_none() {
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "legacy_tls::tests::https_proxy_respects_no_tls_resumption",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(
                    "SSL_CERT_FILE",
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/ca.pem"),
                )
                .env_remove("SSL_CERT_DIR")
                .kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(30), command.output())
                .await
                .expect("HTTPS proxy resumption child timeout")
                .expect("run HTTPS proxy resumption child");
            assert!(
                output.status.success(),
                "HTTPS proxy resumption child failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        for disabled in [false, true] {
            let tls = test_server_config_builder(&rustls::version::TLS13)
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from_pem_slice(SERVER).unwrap()],
                    PrivateKeyDer::from_pem_slice(SERVER_KEY).unwrap(),
                )
                .unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_url = format!(
                "https://localhost:{}",
                listener.local_addr().unwrap().port()
            )
            .parse()
            .unwrap();
            let proxy_task = tokio::spawn(async move {
                let mut resumed = Vec::new();
                for _ in 0..2 {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = acceptor.accept(stream).await.unwrap();
                    resumed.push(
                        stream.get_ref().1.handshake_kind() == Some(rustls::HandshakeKind::Resumed),
                    );
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(stream.read_u8().await.unwrap());
                    }
                    stream
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = stream.shutdown().await;
                }
                resumed
            });
            let mut config = without_identity(&config());
            config.cluster_url = "https://127.0.0.1:1".parse().unwrap();
            config.proxy_url = Some(proxy_url);
            let client = crate::k8s::build_client(config, false, disabled)
                .await
                .unwrap();
            for _ in 0..2 {
                let _ = tokio::time::timeout(Duration::from_secs(5), client.apiserver_version())
                    .await
                    .unwrap();
            }
            assert_eq!(proxy_task.await.unwrap(), vec![false, !disabled]);
        }
    }

    #[tokio::test]
    async fn no_retry_extension_bypasses_server_retry_on_503() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = hits.clone();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                hits_task.fetch_add(1, Ordering::SeqCst);
                let mut buf = Vec::new();
                while !buf.ends_with(b"\r\n\r\n") {
                    if let Ok(b) = stream.read_u8().await {
                        buf.push(b);
                    } else {
                        break;
                    }
                }
                let body = r#"{"kind":"Status","status":"Failure","reason":"ServiceUnavailable","code":503}"#;
                let _ = stream
                    .write_all(
                        format!(
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nRetry-After: 60\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        let mut config = Config::new(url.parse().unwrap());
        config.default_retry = true;
        let client = crate::k8s::build_client(config, false, false)
            .await
            .unwrap();
        let req = http::Request::get("/apis/broken.example/v1")
            .extension(NoRetry)
            .body(Body::empty())
            .unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(2), client.send(req))
            .await
            .expect("NoRetry must not sleep for Retry-After or backoff")
            .unwrap();
        assert_eq!(resp.status(), http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server_task.abort();
    }

    #[tokio::test]
    async fn bearer_auth_extracts_static_token_and_token_file() {
        let mut static_config = without_identity(&config());
        static_config.auth_info.token = Some("static-secret".into());
        let built = crate::k8s::build_exec_client(static_config, false, false)
            .await
            .unwrap();
        let header = built.bearer_auth.header().await.unwrap();
        assert_eq!(header.to_str().unwrap(), "Bearer static-secret");
        assert!(header.is_sensitive());

        let token_path = std::env::temp_dir().join(format!(
            "sofka-bearer-token-file-{}.txt",
            std::process::id()
        ));
        std::fs::write(&token_path, "file-secret").unwrap();
        let mut file_config = without_identity(&config());
        file_config.auth_info.token_file = Some(token_path.to_string_lossy().into_owned());
        let built = crate::k8s::build_exec_client(file_config, false, false)
            .await
            .unwrap();
        let header = built.bearer_auth.header().await.unwrap();
        assert_eq!(header.to_str().unwrap(), "Bearer file-secret");
        assert!(header.is_sensitive());
        let _ = std::fs::remove_file(&token_path);
    }

    #[tokio::test]
    async fn bearer_auth_fails_closed_for_non_bearer_auth_modes() {
        let mut basic = without_identity(&config());
        basic.auth_info.username = Some("alice".into());
        basic.auth_info.password = Some("s3cr3t".into());
        basic.auth_info.token = Some("ignored-by-basic-precedence".into());
        let built = crate::k8s::build_exec_client(basic, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("basic auth"), "{err}");

        let mut cert_only = config();
        cert_only.auth_info.client_certificate_data = Some(STANDARD.encode(CLIENT_V3));
        cert_only.auth_info.token = Some("".into());
        let built = crate::k8s::build_exec_client(cert_only, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("client certificate"), "{err}");

        let mut mixed_cert_token = config();
        mixed_cert_token.auth_info.client_certificate_data = Some(STANDARD.encode(CLIENT_V3));
        mixed_cert_token.auth_info.token = Some("also-a-token".into());
        let built = crate::k8s::build_exec_client(mixed_cert_token, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("client certificate"), "{err}");

        let future_expiry = (Timestamp::now() + SignedDuration::from_secs(3600)).to_string();
        let (gcp_url, gcp_task) = server_with_auth(SERVER, &rustls::version::TLS13, false).await;
        let mut gcp = without_identity(&config());
        gcp.cluster_url = gcp_url;
        gcp.auth_info.auth_provider = Some(kube::config::AuthProviderConfig {
            name: "gcp".into(),
            config: std::collections::HashMap::from([
                ("access-token".into(), "gcp-cached-token".into()),
                ("expiry".into(), future_expiry),
            ]),
            ..Default::default()
        });
        let built = crate::k8s::build_exec_client(gcp, false, false)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), built.client.apiserver_version())
            .await
            .unwrap()
            .unwrap();
        let gcp_request = gcp_task.await.unwrap().unwrap();
        assert!(
            gcp_request.contains("Bearer gcp-cached-token"),
            "{gcp_request}"
        );
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("only oidc auth-provider"), "{err}");

        let mut impersonate_user = without_identity(&config());
        impersonate_user.auth_info.token = Some("underlying-token".into());
        impersonate_user.auth_info.impersonate = Some("alice".into());
        let built = crate::k8s::build_exec_client(impersonate_user, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("impersonation"), "{err}");

        let mut impersonate_groups = without_identity(&config());
        impersonate_groups.auth_info.token = Some("underlying-token".into());
        impersonate_groups.auth_info.impersonate_groups = Some(vec!["system:masters".into()]);
        let built = crate::k8s::build_exec_client(impersonate_groups, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("impersonation"), "{err}");

        let mut impersonate_uid = without_identity(&config());
        impersonate_uid.auth_info.token = Some("underlying-token".into());
        impersonate_uid.auth_info.impersonate_uid = Some("uid-123".into());
        let built = crate::k8s::build_exec_client(impersonate_uid, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("impersonation"), "{err}");

        let mut impersonate_extra = without_identity(&config());
        impersonate_extra.auth_info.token = Some("underlying-token".into());
        impersonate_extra.auth_info.impersonate_user_extra = Some(std::collections::HashMap::from(
            [("scopes".into(), vec!["admin".into()])],
        ));
        let built = crate::k8s::build_exec_client(impersonate_extra, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("impersonation"), "{err}");

        let none = without_identity(&config());
        let built = crate::k8s::build_exec_client(none, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("no bearer token"), "{err}");

        let disconnected = crate::k8s::Cluster::disconnected(None);
        let err = disconnected.bearer_auth().header().await.unwrap_err();
        assert!(err.contains("not connected"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bearer_auth_shares_exec_token_cache_and_refreshes_on_expiry() {
        let count_path = std::env::temp_dir().join(format!(
            "sofka-bearer-exec-count-{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&count_path);
        let future_expiry = (Timestamp::now() + SignedDuration::from_secs(3600)).to_string();
        let (url, task) = server_with_auth(SERVER, &rustls::version::TLS13, false).await;

        let mut cfg = without_identity(&config());
        cfg.cluster_url = url;
        cfg.auth_info.exec = Some(
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1",
                "command": "sh",
                "args": [
                    "-c",
                    "n=$(cat \"$COUNT_FILE\" 2>/dev/null || echo 0); n=$((n + 1)); printf '%s' \"$n\" > \"$COUNT_FILE\"; printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\"kind\":\"ExecCredential\",\"status\":{\"token\":\"tok-%s\",\"expirationTimestamp\":\"%s\"}}' \"$n\" \"$EXPIRY\""
                ],
                "interactiveMode": "Never",
                "env": [
                    {"name": "COUNT_FILE", "value": count_path.to_string_lossy()},
                    {"name": "EXPIRY", "value": future_expiry}
                ]
            }))
            .unwrap(),
        );

        let built = crate::k8s::build_exec_client(cfg, false, false)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), built.client.apiserver_version())
            .await
            .unwrap()
            .unwrap();
        let request = task.await.unwrap().unwrap();
        assert!(request.contains("Bearer tok-1"), "{request}");

        let header = built.bearer_auth.header().await.unwrap();
        assert_eq!(header.to_str().unwrap(), "Bearer tok-1");
        assert!(header.is_sensitive());
        assert_eq!(std::fs::read_to_string(&count_path).unwrap(), "1");
        let _ = std::fs::remove_file(&count_path);

        let refresh_count_path = std::env::temp_dir().join(format!(
            "sofka-bearer-exec-refresh-{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&refresh_count_path);
        let expired = (Timestamp::now() - SignedDuration::from_secs(10)).to_string();
        let later = (Timestamp::now() + SignedDuration::from_secs(3600)).to_string();
        let (refresh_url, refresh_task) =
            server_with_auth(SERVER, &rustls::version::TLS13, false).await;
        let mut refresh_cfg = without_identity(&config());
        refresh_cfg.cluster_url = refresh_url;
        refresh_cfg.auth_info.exec = Some(
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1",
                "command": "sh",
                "args": [
                    "-c",
                    "n=$(cat \"$COUNT_FILE\" 2>/dev/null || echo 0); n=$((n + 1)); printf '%s' \"$n\" > \"$COUNT_FILE\"; if [ \"$n\" = \"1\" ]; then exp=\"$EXP1\"; else exp=\"$EXP2\"; fi; printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\"kind\":\"ExecCredential\",\"status\":{\"token\":\"refreshed-%s\",\"expirationTimestamp\":\"%s\"}}' \"$n\" \"$exp\""
                ],
                "interactiveMode": "Never",
                "env": [
                    {"name": "COUNT_FILE", "value": refresh_count_path.to_string_lossy()},
                    {"name": "EXP1", "value": expired},
                    {"name": "EXP2", "value": later}
                ]
            }))
            .unwrap(),
        );
        let built = crate::k8s::build_exec_client(refresh_cfg, false, false)
            .await
            .unwrap();
        let header = built.bearer_auth.header().await.unwrap();
        assert_eq!(header.to_str().unwrap(), "Bearer refreshed-2");
        let cached = built.bearer_auth.header().await.unwrap();
        assert_eq!(cached.to_str().unwrap(), "Bearer refreshed-2");
        tokio::time::timeout(Duration::from_secs(5), built.client.apiserver_version())
            .await
            .unwrap()
            .unwrap();
        let refresh_request = refresh_task.await.unwrap().unwrap();
        assert!(
            refresh_request.contains("Bearer refreshed-2"),
            "{refresh_request}"
        );
        assert_eq!(std::fs::read_to_string(&refresh_count_path).unwrap(), "2");
        let _ = std::fs::remove_file(&refresh_count_path);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bearer_auth_exec_client_cert_fails_closed_and_refresh_error_formats_mfa() {
        let credential = serde_json::json!({
            "apiVersion": "client.authentication.k8s.io/v1",
            "kind": "ExecCredential",
            "status": {
                "clientCertificateData": std::str::from_utf8(CLIENT_V3).unwrap(),
                "clientKeyData": std::str::from_utf8(KEY).unwrap()
            }
        });
        let mut cert_cfg = without_identity(&config());
        cert_cfg.auth_info.exec = Some(
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1",
                "command": "sh",
                "args": ["-c", "printf '%s' \"$CRED\""],
                "interactiveMode": "Never",
                "env": [{"name": "CRED", "value": credential.to_string()}]
            }))
            .unwrap(),
        );
        let built = crate::k8s::build_exec_client(cert_cfg, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("client certificate"), "{err}");

        let token_cred = serde_json::json!({
            "apiVersion": "client.authentication.k8s.io/v1",
            "kind": "ExecCredential",
            "status": {
                "token": "exec-token-with-static-cert"
            }
        });
        let mut mixed_exec_cfg = config();
        mixed_exec_cfg.auth_info.client_certificate_data = Some(STANDARD.encode(CLIENT_V3));
        mixed_exec_cfg.auth_info.exec = Some(
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1",
                "command": "sh",
                "args": ["-c", "printf '%s' \"$CRED\""],
                "interactiveMode": "Never",
                "env": [{"name": "CRED", "value": token_cred.to_string()}]
            }))
            .unwrap(),
        );
        let built = crate::k8s::build_exec_client(mixed_exec_cfg, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("client certificate"), "{err}");

        let mut impersonate_exec_cfg = without_identity(&config());
        impersonate_exec_cfg.auth_info.impersonate = Some("bob".into());
        impersonate_exec_cfg.auth_info.exec = Some(
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1",
                "command": "sh",
                "args": ["-c", "printf '%s' \"$CRED\""],
                "interactiveMode": "Never",
                "env": [{"name": "CRED", "value": token_cred.to_string()}]
            }))
            .unwrap(),
        );
        let built = crate::k8s::build_exec_client(impersonate_exec_cfg, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("impersonation"), "{err}");

        let mfa_count =
            std::env::temp_dir().join(format!("sofka-bearer-exec-mfa-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&mfa_count);
        let expired = (Timestamp::now() - SignedDuration::from_secs(10)).to_string();
        let mut mfa_cfg = without_identity(&config());
        mfa_cfg.auth_info.exec = Some(
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1",
                "command": "sh",
                "args": [
                    "-c",
                    "if [ ! -f \"$FLAG\" ]; then touch \"$FLAG\"; printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\"kind\":\"ExecCredential\",\"status\":{\"token\":\"initial\",\"expirationTimestamp\":\"%s\"}}' \"$EXP\"; else printf 'Enter MFA code: ' >&2; exit 1; fi"
                ],
                "interactiveMode": "Never",
                "env": [
                    {"name": "FLAG", "value": mfa_count.to_string_lossy()},
                    {"name": "EXP", "value": expired}
                ]
            }))
            .unwrap(),
        );
        let built = crate::k8s::build_exec_client(mfa_cfg, false, false)
            .await
            .unwrap();
        let err = built.bearer_auth.header().await.unwrap_err();
        assert!(err.contains("MFA code required"), "{err}");
        let _ = std::fs::remove_file(&mfa_count);
    }
}
