use anyhow::{Context as _, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use kube::{
    Config,
    config::{AuthInfo, KubeConfigOptions, Kubeconfig, KubeconfigError},
};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use secrecy::ExposeSecret;

/// Loaded Kubernetes client configuration together with the context metadata
/// belonging to that exact source (never mixed across a broken kubeconfig and
/// an in-cluster fallback).
pub(crate) struct LoadedConfig {
    pub config: Config,
    pub context: String,
    pub cli_context: Option<String>,
    pub cluster_name: String,
    pub context_namespace: Option<String>,
}

/// Build a [`Config`] directly from an in-memory [`Kubeconfig`] with proxy
/// settings resolved via [`super::proxy::apply`].
///
/// Building [`Config`] directly avoids kube-rs's strict `NoProxy::from_env()`
/// parser, which fails the entire kubeconfig on harmless entries like a
/// trailing comma, so sofka never has to mutate process-wide `NO_PROXY` env
/// variables.
pub(crate) fn from_custom(kubeconfig: Kubeconfig, options: &KubeConfigOptions) -> Result<Config> {
    Ok(build_from_kubeconfig(kubeconfig, options, false)?.config)
}

/// Load a Kubernetes [`Config`], context metadata, and resolved proxy settings.
///
/// When `context` is `Some(name)`, loads that context from the kubeconfig
/// without falling back to in-cluster credentials. When `context` is `None`,
/// tries the kubeconfig first and falls back to in-cluster credentials if
/// kubeconfig loading fails, without carrying any metadata or proxy settings
/// over from the broken kubeconfig.
pub(crate) fn load(context: Option<&str>) -> Result<LoadedConfig> {
    if let Some(name) = context {
        let kubeconfig = Kubeconfig::read().context("reading kubeconfig")?;
        let options = KubeConfigOptions {
            context: Some(name.to_owned()),
            cluster: None,
            user: None,
        };
        return build_from_kubeconfig(kubeconfig, &options, true)
            .with_context(|| format!("building config for context '{name}'"));
    }
    infer_with(Kubeconfig::read, Config::incluster)
}

pub(super) fn infer_with<R, I, E1, E2>(
    read_kubeconfig: R,
    load_incluster: I,
) -> Result<LoadedConfig>
where
    R: FnOnce() -> std::result::Result<Kubeconfig, E1>,
    I: FnOnce() -> std::result::Result<Config, E2>,
    E1: Into<anyhow::Error>,
    E2: Into<anyhow::Error>,
{
    let (missing_current, kc_error) = match read_kubeconfig().map_err(Into::into) {
        Ok(kubeconfig) => {
            let missing_current = kubeconfig
                .current_context
                .as_deref()
                .is_none_or(str::is_empty);
            match build_from_kubeconfig(kubeconfig, &KubeConfigOptions::default(), true) {
                Ok(loaded) => return Ok(loaded),
                Err(error) => (missing_current, error),
            }
        }
        Err(error) => (false, error),
    };

    if let Ok(mut config) = load_incluster() {
        config.apply_debug_overrides();
        super::proxy::apply(&mut config, None).context("resolving proxy for in-cluster config")?;
        return Ok(LoadedConfig {
            config,
            context: "default".into(),
            cli_context: None,
            cluster_name: String::new(),
            context_namespace: None,
        });
    }

    if missing_current {
        return Err(super::MissingCurrentContext.into());
    }
    Err(kc_error).context("loading kubeconfig (is KUBECONFIG / ~/.kube/config present?)")
}

fn build_from_kubeconfig(
    mut kubeconfig: Kubeconfig,
    options: &KubeConfigOptions,
    apply_debug: bool,
) -> Result<LoadedConfig> {
    // Go's base64 decoder ignores CR and LF, including after YAML !!binary decoding.
    for entry in &mut kubeconfig.clusters {
        if let Some(cluster) = &mut entry.cluster
            && let Some(data) = &mut cluster.certificate_authority_data
        {
            strip_line_breaks(data);
        }
    }
    for entry in &mut kubeconfig.auth_infos {
        if let Some(auth) = &mut entry.auth_info {
            if let Some(data) = &mut auth.client_certificate_data {
                strip_line_breaks(data);
            }
            if let Some(data) = &auth.client_key_data
                && data.expose_secret().contains(['\r', '\n'])
            {
                let mut normalized = data.expose_secret().to_owned();
                strip_line_breaks(&mut normalized);
                auth.client_key_data = Some(normalized.into());
            }
        }
    }

    let context_name = options
        .context
        .as_deref()
        .or(kubeconfig.current_context.as_deref())
        .filter(|name| !name.is_empty())
        .ok_or(KubeconfigError::CurrentContextNotSet)?
        .to_owned();

    let current_context = kubeconfig
        .contexts
        .iter()
        .find(|entry| entry.name == context_name)
        .and_then(|entry| entry.context.clone())
        .ok_or_else(|| KubeconfigError::LoadContext(context_name.clone()))?;

    let cluster_name = options
        .cluster
        .as_deref()
        .unwrap_or(&current_context.cluster);
    let cluster = kubeconfig
        .clusters
        .iter()
        .find(|entry| entry.name == cluster_name)
        .and_then(|entry| entry.cluster.clone())
        .ok_or_else(|| KubeconfigError::LoadClusterOfContext(cluster_name.to_owned()))?;

    let mut auth_info = match options.user.as_deref().or(current_context.user.as_deref()) {
        Some(user) => kubeconfig
            .auth_infos
            .iter()
            .find(|entry| entry.name == user)
            .and_then(|entry| entry.auth_info.clone())
            .unwrap_or_default(),
        None => AuthInfo::default(),
    };

    if let Some(exec_config) = &mut auth_info.exec
        && exec_config.provide_cluster_info
    {
        exec_config.cluster = Some((&cluster).try_into()?);
    }

    let cluster_url = cluster
        .server
        .clone()
        .ok_or(KubeconfigError::MissingClusterUrl)?
        .parse::<http::Uri>()
        .map_err(KubeconfigError::ParseClusterUrl)?;

    let root_cert = load_ca_bundle(&cluster)?;
    let context_namespace = current_context
        .namespace
        .clone()
        .filter(|ns| !ns.is_empty());

    let mut config = Config::new(cluster_url);
    config.default_namespace = context_namespace
        .clone()
        .unwrap_or_else(|| String::from("default"));
    config.root_cert = root_cert;
    config.accept_invalid_certs = cluster.insecure_skip_tls_verify.unwrap_or(false);
    config.disable_compression = cluster.disable_compression.unwrap_or(false);
    config.auth_info = auth_info;
    config.tls_server_name = cluster.tls_server_name.clone();

    if apply_debug {
        config.apply_debug_overrides();
    }
    super::proxy::apply(&mut config, cluster.proxy_url.as_deref())?;

    Ok(LoadedConfig {
        config,
        context: context_name.clone(),
        cli_context: Some(context_name),
        cluster_name: cluster_name.to_owned(),
        context_namespace,
    })
}

fn load_ca_bundle(cluster: &kube::config::Cluster) -> Result<Option<Vec<Vec<u8>>>> {
    let raw = if let Some(data) = &cluster.certificate_authority_data {
        Some(
            STANDARD
                .decode(data)
                .context("decoding certificate-authority-data")?,
        )
    } else if let Some(path) = &cluster.certificate_authority {
        Some(
            std::fs::read(path)
                .with_context(|| format!("reading certificate-authority '{path}'"))?,
        )
    } else {
        None
    };
    let Some(pem) = raw else {
        return Ok(None);
    };
    let certs = CertificateDer::pem_slice_iter(&pem)
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("parsing PEM certificate authority")?
        .into_iter()
        .map(|der| der.to_vec())
        .collect();
    Ok(Some(certs))
}

fn strip_line_breaks(data: &mut String) {
    data.retain(|c| c != '\r' && c != '\n');
}

#[cfg(test)]
pub(crate) fn fixture(binary: bool, wrapped: bool) -> String {
    fn wrap(value: &str) -> String {
        value
            .as_bytes()
            .chunks(76)
            .map(|line| format!("{}\r\n", std::str::from_utf8(line).unwrap()))
            .collect()
    }
    let mut yaml = String::from(
        "apiVersion: v1\nkind: Config\ncurrent-context: target\nclusters:\n- name: c\n  cluster:\n    server: https://127.0.0.1:1\n",
    );
    for (field, pem) in [
        (
            "certificate-authority-data",
            include_bytes!("../../tests/fixtures/tls/ca.pem").as_slice(),
        ),
        (
            "client-certificate-data",
            include_bytes!("../../tests/fixtures/tls/client.pem").as_slice(),
        ),
        (
            "client-key-data",
            include_bytes!("../../tests/fixtures/tls/client.key").as_slice(),
        ),
    ] {
        if field == "client-certificate-data" {
            yaml.push_str("users:\n- name: u\n  user:\n");
        }
        let mut data = STANDARD.encode(pem);
        if wrapped {
            data = wrap(&data);
        }
        if binary {
            data = wrap(&STANDARD.encode(data));
        }
        yaml.push_str(&format!(
            "    {field}: {}|-\n",
            if binary { "!!binary " } else { "" }
        ));
        for line in data.lines() {
            yaml.push_str(&format!("      {line}\n"));
        }
    }
    yaml.push_str("contexts:\n- name: target\n  context:\n    cluster: c\n    user: u\n");
    yaml
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wrapped_certificate_data_builds_a_client() {
        for binary in [false, true] {
            for wrapped in [false, true] {
                let config = Kubeconfig::from_yaml(&fixture(binary, wrapped)).unwrap();
                let config = from_custom(config, &Default::default()).unwrap();
                assert!(!config.root_cert.as_ref().unwrap().is_empty());
                super::super::build_client(config, false, false)
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn invalid_base64_is_still_rejected() {
        for invalid in [' ', '\t', '!'] {
            for field in ["ca", "certificate", "key"] {
                let mut config = Kubeconfig::from_yaml(&fixture(false, false)).unwrap();
                let auth = config.auth_infos[0].auth_info.as_mut().unwrap();
                match field {
                    "ca" => config.clusters[0]
                        .cluster
                        .as_mut()
                        .unwrap()
                        .certificate_authority_data
                        .as_mut()
                        .unwrap()
                        .insert(4, invalid),
                    "certificate" => auth
                        .client_certificate_data
                        .as_mut()
                        .unwrap()
                        .insert(4, invalid),
                    _ => {
                        let mut data = auth
                            .client_key_data
                            .as_ref()
                            .unwrap()
                            .expose_secret()
                            .to_owned();
                        data.insert(4, invalid);
                        auth.client_key_data = Some(data.into());
                    }
                }
                let result = from_custom(config, &Default::default());
                if field == "ca" {
                    assert!(result.is_err());
                } else {
                    assert!(
                        super::super::build_client(result.unwrap(), false, false)
                            .await
                            .is_err()
                    );
                }
            }
        }
    }

    #[test]
    fn incluster_fallback_is_not_polluted_by_broken_kubeconfig_metadata() {
        // Broken kubeconfig: has a current-context, namespace, and explicit proxy-url,
        // but fails validation because its CA data is invalid base64.
        let broken = Kubeconfig::from_yaml(
            r#"
apiVersion: v1
kind: Config
current-context: broken-prod
clusters:
- name: prod
  cluster:
    server: https://broken.example:6443
    proxy-url: http://broken-proxy.invalid:8080
    certificate-authority-data: "!!!not-base64!!!"
contexts:
- name: broken-prod
  context:
    cluster: prod
    namespace: leaked-namespace
"#,
        )
        .unwrap();

        let mut incluster = Config::new("https://10.96.0.1:443".parse().unwrap());
        incluster.default_namespace = "service-account-ns".into();
        incluster.auth_info.token_file = Some("/var/run/secrets/token".into());

        let loaded = infer_with(
            || Ok::<_, anyhow::Error>(broken),
            || Ok::<_, anyhow::Error>(incluster),
        )
        .unwrap();
        assert_eq!(loaded.context, "default");
        assert_eq!(loaded.cli_context, None);
        assert_eq!(loaded.context_namespace, None);
        assert_eq!(loaded.config.default_namespace, "service-account-ns");
        assert_ne!(
            loaded
                .config
                .proxy_url
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("http://broken-proxy.invalid:8080/")
        );
    }

    #[test]
    fn missing_current_context_error_preserved_when_incluster_unavailable() {
        for current_context in [None, Some(String::new())] {
            let kc = Kubeconfig {
                current_context,
                ..Default::default()
            };
            let err = infer_with(
                || Ok::<_, anyhow::Error>(kc),
                || Err::<Config, _>(anyhow::anyhow!("not in cluster")),
            )
            .err()
            .expect("must fail");
            assert!(err.is::<super::super::MissingCurrentContext>(), "{err}");
        }
    }
}
