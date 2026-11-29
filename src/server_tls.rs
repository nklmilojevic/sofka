//! Accept an exact configured server certificate without disabling TLS checks.

use std::sync::Arc;
use std::time::Duration;

use kube::Config;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
    client::{
        WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        verify_server_name,
    },
    pki_types::{CertificateDer, ServerName, UnixTime},
    server::ParsedCertificate,
};
use x509_parser::{
    extensions::{ExtendedKeyUsage, KeyUsage},
    oid_registry::{
        OID_X509_EXT_BASIC_CONSTRAINTS, OID_X509_EXT_EXTENDED_KEY_USAGE, OID_X509_EXT_KEY_USAGE,
        OID_X509_EXT_NAME_CONSTRAINTS, OID_X509_EXT_SUBJECT_ALT_NAME,
    },
    prelude::*,
};

pub(crate) fn configured_roots(config: &Config) -> Option<&[Vec<u8>]> {
    // Insecure mode and reloading CA files keep their dedicated kube-rs verifiers.
    if config.accept_invalid_certs || config.root_cert_file.is_some() {
        return None;
    }
    config.root_cert.as_deref().filter(|roots| {
        // A certificate without a server name cannot pass hostname verification.
        // Keep ordinary kubeconfigs on the standard client construction path.
        roots.iter().any(|der| {
            X509Certificate::from_der(der)
                .is_ok_and(|(_, cert)| cert.subject_alternative_name().ok().flatten().is_some())
        })
    })
}

pub(crate) fn install(tls: &mut ClientConfig, roots: &[Vec<u8>]) -> anyhow::Result<()> {
    let verifier = ConfiguredCertificateVerifier::new(roots, tls.crypto_provider().clone())?;
    tls.dangerous().set_certificate_verifier(Arc::new(verifier));
    Ok(())
}

#[derive(Debug)]
struct ConfiguredCertificateVerifier {
    roots: Vec<CertificateDer<'static>>,
    standard: Arc<WebPkiServerVerifier>,
}

impl ConfiguredCertificateVerifier {
    fn new(
        roots: &[Vec<u8>],
        provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> anyhow::Result<Self> {
        let roots: Vec<_> = roots.iter().cloned().map(CertificateDer::from).collect();
        let mut store = RootCertStore::empty();
        for root in &roots {
            store.add(root.clone())?;
        }
        let standard =
            WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider).build()?;
        Ok(Self { roots, standard })
    }
}

impl ServerCertVerifier for ConfiguredCertificateVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let error = match self.standard.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(verified) => return Ok(verified),
            Err(error) => error,
        };
        if !self.roots.iter().any(|root| root == end_entity) {
            return Err(error);
        }
        // Parse and validate every X.509 constraint explicitly rather than
        // relying on WebPKI's internal check ordering or downcasting
        // cross-crate `webpki::Error` types.
        let cert = parse_pinned_cert(end_entity)?;
        let is_ca = cert
            .basic_constraints()
            .map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?
            .is_some_and(|bc| bc.value.ca);
        // An exact pin may only supply trust when the issuer is absent
        // (`UnknownIssuer`) or when WebPKI rejects a pinned CA used as an
        // end-entity (`CaUsedAsEndEntity` wrapped in `CertificateError::Other`).
        let eligible = matches!(
            error,
            Error::InvalidCertificate(CertificateError::UnknownIssuer)
        ) || (is_ca && is_ca_used_as_end_entity(&error));
        if !eligible {
            return Err(error);
        }

        check_validity(&cert, now)?;
        check_usage(&cert)?;
        verify_server_name(&ParsedCertificate::try_from(end_entity)?, server_name)?;
        // The exact DER match supplies trust. The TLS signature checks below still
        // require the peer to prove that it has the corresponding private key.
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.standard.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.standard.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.standard.supported_verify_schemes()
    }
}

fn is_ca_used_as_end_entity(error: &Error) -> bool {
    match error {
        Error::InvalidCertificate(CertificateError::Other(other)) => {
            format!("{other:?}").contains("CaUsedAsEndEntity")
                || other.to_string().contains("CaUsedAsEndEntity")
        }
        _ => false,
    }
}

fn parse_pinned_cert(der: &[u8]) -> Result<X509Certificate<'_>, Error> {
    let bad_encoding = || Error::InvalidCertificate(CertificateError::BadEncoding);
    let (rest, cert) = X509Certificate::from_der(der).map_err(|_| bad_encoding())?;
    if !rest.is_empty() || cert.version() != X509Version::V3 {
        return Err(bad_encoding());
    }
    Ok(cert)
}

fn check_validity(cert: &X509Certificate<'_>, now: UnixTime) -> Result<(), Error> {
    let validity = cert.validity();
    let not_before = validity.not_before.timestamp();
    let not_after = validity.not_after.timestamp();
    let now_secs = i64::try_from(now.as_secs()).map_err(|_| CertificateError::Expired)?;
    if not_before > not_after {
        return Err(CertificateError::Expired.into());
    }
    if now_secs < not_before {
        return Err(match u64::try_from(not_before) {
            Ok(secs) => CertificateError::NotValidYetContext {
                time: now,
                not_before: UnixTime::since_unix_epoch(Duration::from_secs(secs)),
            },
            Err(_) => CertificateError::NotValidYet,
        }
        .into());
    }
    if now_secs > not_after {
        return Err(match u64::try_from(not_after) {
            Ok(secs) => CertificateError::ExpiredContext {
                time: now,
                not_after: UnixTime::since_unix_epoch(Duration::from_secs(secs)),
            },
            Err(_) => CertificateError::Expired,
        }
        .into());
    }
    Ok(())
}

fn check_usage(cert: &X509Certificate<'_>) -> Result<(), Error> {
    let bad_encoding = || Error::InvalidCertificate(CertificateError::BadEncoding);
    cert.extensions_map().map_err(|_| bad_encoding())?;
    for extension in cert.extensions() {
        // Name constraints require path validation. Do not bypass them through a pin.
        if extension.oid == OID_X509_EXT_NAME_CONSTRAINTS {
            return Err(CertificateError::UnhandledCriticalExtension.into());
        }
        if extension.critical
            && extension.oid != OID_X509_EXT_BASIC_CONSTRAINTS
            && extension.oid != OID_X509_EXT_KEY_USAGE
            && extension.oid != OID_X509_EXT_EXTENDED_KEY_USAGE
            && extension.oid != OID_X509_EXT_SUBJECT_ALT_NAME
        {
            return Err(CertificateError::UnhandledCriticalExtension.into());
        }
    }
    if let Some(extension) = cert
        .get_extension_unique(&OID_X509_EXT_KEY_USAGE)
        .map_err(|_| bad_encoding())?
    {
        let (rest, usage) = KeyUsage::from_der(extension.value).map_err(|_| bad_encoding())?;
        if !rest.is_empty() {
            return Err(bad_encoding());
        }
        if !usage.digital_signature() {
            return Err(CertificateError::InvalidPurpose.into());
        }
    }
    if let Some(extension) = cert
        .get_extension_unique(&OID_X509_EXT_EXTENDED_KEY_USAGE)
        .map_err(|_| bad_encoding())?
    {
        let (rest, usage) =
            ExtendedKeyUsage::from_der(extension.value).map_err(|_| bad_encoding())?;
        if !rest.is_empty() {
            return Err(bad_encoding());
        }
        // Require explicit id-kp-serverAuth; do not accept anyExtendedKeyUsage
        // (2.5.29.37.0) where serverAuth is required.
        if !usage.server_auth {
            return Err(CertificateError::InvalidPurpose.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::pem::PemObject;

    const PROXY: &[u8] = include_bytes!("../tests/fixtures/tls/proxy-ca.pem");
    const SERVER_AUTH: &[u8] = include_bytes!("../tests/fixtures/tls/proxy-ca-server-auth.pem");
    const CA: &[u8] = include_bytes!("../tests/fixtures/tls/ca.pem");
    const SERVER: &[u8] = include_bytes!("../tests/fixtures/tls/server.pem");
    const NOW: u64 = 1_800_000_000;

    fn verifier(roots: &[&[u8]]) -> ConfiguredCertificateVerifier {
        let roots: Vec<_> = roots
            .iter()
            .map(|pem| CertificateDer::from_pem_slice(pem).unwrap().to_vec())
            .collect();
        ConfiguredCertificateVerifier::new(
            &roots,
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        )
        .unwrap()
    }

    fn verify(
        verifier: &ConfiguredCertificateVerifier,
        pem: &[u8],
        name: &str,
        time: u64,
    ) -> Result<ServerCertVerified, Error> {
        verifier.verify_server_cert(
            &CertificateDer::from_pem_slice(pem).unwrap(),
            &[],
            &ServerName::try_from(name).unwrap(),
            &[],
            UnixTime::since_unix_epoch(Duration::from_secs(time)),
        )
    }

    /// Encode a single ASN.1 DER TLV with tag and content bytes.
    fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = content.len();
        if len < 0x80 {
            out.push(len as u8);
        } else if len <= 0xff {
            out.push(0x81);
            out.push(len as u8);
        } else {
            out.push(0x82);
            out.push((len >> 8) as u8);
            out.push((len & 0xff) as u8);
        }
        out.extend_from_slice(content);
        out
    }

    /// Build a syntactically valid DER X.509 v3 CA certificate carrying
    /// `anyExtendedKeyUsage` (2.5.29.37.0) instead of `id-kp-serverAuth`,
    /// reusing the structure/key/validity of `PROXY`.
    fn der_with_any_eku(base_pem: &[u8]) -> Vec<u8> {
        let base_der = CertificateDer::from_pem_slice(base_pem).unwrap();
        let (_, base) = X509Certificate::from_der(&base_der).unwrap();
        let tbs = &base.tbs_certificate;
        let mut ext_items = Vec::new();
        for ext in tbs.extensions() {
            if ext.oid == OID_X509_EXT_EXTENDED_KEY_USAGE {
                continue;
            }
            let mut body = der_tlv(0x06, ext.oid.as_bytes());
            if ext.critical {
                body.extend_from_slice(&[0x01, 0x01, 0xff]);
            }
            body.extend_from_slice(&der_tlv(0x04, ext.value));
            ext_items.extend_from_slice(&der_tlv(0x30, &body));
        }
        // ExtendedKeyUsage extension (2.5.29.37) with anyExtendedKeyUsage (2.5.29.37.0).
        let any_eku_oid = der_tlv(0x06, &[0x55, 0x1d, 0x25, 0x00]);
        let eku_seq = der_tlv(0x30, &any_eku_oid);
        let mut eku_ext = der_tlv(0x06, &[0x55, 0x1d, 0x25]);
        eku_ext.extend_from_slice(&der_tlv(0x04, &eku_seq));
        ext_items.extend_from_slice(&der_tlv(0x30, &eku_ext));

        // Rebuild TBS with the same fields up to SubjectPublicKeyInfo + new [3] extensions.
        let mut tbs_body = Vec::new();
        tbs_body.extend_from_slice(&der_tlv(0xa0, &[0x02, 0x01, 0x02])); // v3
        tbs_body.extend_from_slice(&der_tlv(0x02, tbs.raw_serial()));
        // Reuse algorithm, issuer, validity, subject, spki directly from the parsed DER.
        let (_, outer_seq) = x509_parser::der_parser::ber::parse_ber_sequence(&base_der).unwrap();
        let outer_items = outer_seq.as_sequence().unwrap();
        let (_, tbs_seq) = x509_parser::der_parser::ber::parse_ber_sequence(tbs.as_ref()).unwrap();
        let tbs_items = tbs_seq.as_sequence().unwrap();
        // tbs_items: [0]=version, [1]=serial, [2]=sigAlg, [3]=issuer, [4]=validity, [5]=subject, [6]=spki, [7]=extensions
        // Grab raw slices for items 2..=6 by locating the end of serial in tbs.as_ref().
        let tbs_raw = tbs.as_ref();
        let spki_raw = tbs.subject_pki.raw;
        let spki_end = tbs_raw
            .windows(spki_raw.len())
            .position(|w| w == spki_raw)
            .unwrap()
            + spki_raw.len();
        // Locate start of sigAlg (item 2) right after serial.
        let serial_raw = tbs.raw_serial();
        let serial_pos = tbs_raw
            .windows(serial_raw.len())
            .position(|w| w == serial_raw)
            .unwrap();
        let sig_alg_start = serial_pos + serial_raw.len();
        assert!(tbs_items.len() >= 7);
        assert!(outer_items.len() == 3);
        tbs_body.extend_from_slice(&tbs_raw[sig_alg_start..spki_end]);
        tbs_body.extend_from_slice(&der_tlv(0xa3, &der_tlv(0x30, &ext_items)));
        let new_tbs = der_tlv(0x30, &tbs_body);

        // Reuse outer signatureAlgorithm + signatureValue bytes from base_der.
        let tbs_pos = base_der
            .windows(tbs_raw.len())
            .position(|w| w == tbs_raw)
            .unwrap();
        let tail = &base_der[tbs_pos + tbs_raw.len()..];
        let mut cert_body = new_tbs;
        cert_body.extend_from_slice(tail);
        der_tlv(0x30, &cert_body)
    }

    #[test]
    fn pinned_leaf_keeps_certificate_checks() {
        let verifier = verifier(&[SERVER]);
        verify(&verifier, SERVER, "localhost", NOW).unwrap();
        assert!(verify(&verifier, SERVER, "wrong.example", NOW).is_err());
        for time in [1_500_000_000, 5_000_000_000] {
            assert!(verify(&verifier, SERVER, "localhost", time).is_err());
        }
        // These certificates share the server key but do not match the pin.
        for pem in [PROXY, SERVER_AUTH] {
            assert!(verify(&verifier, pem, "localhost", NOW).is_err());
        }
    }

    #[test]
    fn pinned_leaf_allows_exec_credentials() {
        let mut config = Config::new("https://localhost".parse().unwrap());
        config.root_cert = Some(vec![
            CertificateDer::from_pem_slice(SERVER).unwrap().to_vec(),
        ]);
        assert!(configured_roots(&config).is_some());
        config.auth_info.exec = Some(kube::config::ExecConfig::default());
        assert!(configured_roots(&config).is_some());
    }

    #[test]
    fn configured_ca_accepts_dns_ip_and_wildcard_names() {
        for pem in [PROXY, SERVER_AUTH] {
            let verifier = verifier(&[CA, pem]);
            for name in ["localhost", "127.0.0.1", "cluster.proxy.example"] {
                verify(&verifier, pem, name, NOW).unwrap();
            }
            for name in ["wrong.example", "127.0.0.2", "a.b.proxy.example"] {
                assert!(verify(&verifier, pem, name, NOW).is_err(), "{name}");
            }
        }
    }

    #[test]
    fn configured_ca_still_checks_validity_dates() {
        let verifier = verifier(&[PROXY]);
        for time in [1_500_000_000, 5_000_000_000] {
            let error = verify(&verifier, PROXY, "localhost", time).unwrap_err();
            assert!(
                matches!(
                    error,
                    Error::InvalidCertificate(
                        CertificateError::ExpiredContext { .. }
                            | CertificateError::NotValidYetContext { .. }
                    )
                ),
                "{error:?}"
            );
        }
        // Direct check_validity enforces bounds independently of WebPKI ordering.
        let der = CertificateDer::from_pem_slice(PROXY).unwrap();
        let cert = parse_pinned_cert(&der).unwrap();
        assert!(matches!(
            check_validity(
                &cert,
                UnixTime::since_unix_epoch(Duration::from_secs(1_500_000_000))
            ),
            Err(Error::InvalidCertificate(
                CertificateError::NotValidYetContext { .. }
            ))
        ));
        assert!(matches!(
            check_validity(
                &cert,
                UnixTime::since_unix_epoch(Duration::from_secs(5_000_000_000))
            ),
            Err(Error::InvalidCertificate(
                CertificateError::ExpiredContext { .. }
            ))
        ));
        assert!(
            check_validity(&cert, UnixTime::since_unix_epoch(Duration::from_secs(NOW))).is_ok()
        );
    }

    #[test]
    fn any_extended_key_usage_is_rejected() {
        let der = der_with_any_eku(PROXY);
        let cert = parse_pinned_cert(&der).unwrap();
        assert!(matches!(
            check_usage(&cert),
            Err(Error::InvalidCertificate(CertificateError::InvalidPurpose))
        ));
        let verifier = ConfiguredCertificateVerifier::new(
            std::slice::from_ref(&der),
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        )
        .unwrap();
        let error = verifier
            .verify_server_cert(
                &CertificateDer::from(der),
                &[],
                &ServerName::try_from("localhost").unwrap(),
                &[],
                UnixTime::since_unix_epoch(Duration::from_secs(NOW)),
            )
            .unwrap_err();
        assert!(
            matches!(
                error,
                Error::InvalidCertificate(
                    CertificateError::InvalidPurpose
                        | CertificateError::InvalidPurposeContext { .. }
                )
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_shared_key_or_subject_does_not_replace_an_exact_certificate_match() {
        let verifier = verifier(&[PROXY]);
        let error = verify(&verifier, SERVER_AUTH, "localhost", NOW).unwrap_err();
        assert!(matches!(
            error,
            Error::InvalidCertificate(CertificateError::Other(_))
        ));
        assert!(verify(&verifier, SERVER, "localhost", NOW).is_err());
    }

    #[test]
    fn configured_ca_does_not_skip_usage_or_extension_checks() {
        for pem in [
            include_bytes!("../tests/fixtures/tls/proxy-ca-client-auth.pem").as_slice(),
            include_bytes!("../tests/fixtures/tls/proxy-ca-key-cert-sign.pem").as_slice(),
            include_bytes!("../tests/fixtures/tls/proxy-ca-critical.pem").as_slice(),
            include_bytes!("../tests/fixtures/tls/proxy-ca-malformed-ku.pem").as_slice(),
            include_bytes!("../tests/fixtures/tls/proxy-ca-constrained.pem").as_slice(),
        ] {
            assert!(verify(&verifier(&[pem]), pem, "localhost", NOW).is_err());
        }
    }

    #[test]
    fn ordinary_server_certificates_keep_standard_verification() {
        let verifier = verifier(&[CA, PROXY]);
        verify(&verifier, SERVER, "localhost", NOW).unwrap();
        assert!(verify(&verifier, SERVER, "wrong.example", NOW).is_err());
        assert!(verify(&verifier, PROXY, "localhost", NOW).is_ok());
        let untrusted = verifier.standard.verify_server_cert(
            &CertificateDer::from_pem_slice(PROXY).unwrap(),
            &[],
            &ServerName::try_from("localhost").unwrap(),
            &[],
            UnixTime::since_unix_epoch(Duration::from_secs(NOW)),
        );
        let untrusted_err = untrusted.unwrap_err();
        assert!(is_ca_used_as_end_entity(&untrusted_err));
        assert!(!is_ca_used_as_end_entity(&Error::InvalidCertificate(
            CertificateError::Other(rustls::OtherError(Arc::new(std::io::Error::other(
                "UnsupportedCertVersion"
            ))))
        )));
    }

    #[test]
    fn platform_trust_insecure_mode_and_ca_reload_keep_the_kube_verifier() {
        let mut config = Config::new("https://localhost".parse().unwrap());
        assert!(configured_roots(&config).is_none());
        config.root_cert = Some(vec![CertificateDer::from_pem_slice(CA).unwrap().to_vec()]);
        assert!(configured_roots(&config).is_none());
        config.root_cert = Some(vec![
            CertificateDer::from_pem_slice(PROXY).unwrap().to_vec(),
        ]);
        assert!(configured_roots(&config).is_some());
        config.accept_invalid_certs = true;
        assert!(configured_roots(&config).is_none());
        config.accept_invalid_certs = false;
        config.root_cert_file = Some("/test/ca.pem".into());
        assert!(configured_roots(&config).is_none());
    }

    #[test]
    fn configured_roots_applies_regardless_of_auth_provider() {
        let mut config = Config::new("https://localhost".parse().unwrap());
        config.root_cert = Some(vec![
            CertificateDer::from_pem_slice(PROXY).unwrap().to_vec(),
        ]);
        for name in ["oidc", "gcp", "azure", "unknown"] {
            config.auth_info.auth_provider = Some(kube::config::AuthProviderConfig {
                name: name.into(),
                ..Default::default()
            });
            assert!(configured_roots(&config).is_some(), "{name}");
        }
        config.auth_info.exec = Some(kube::config::ExecConfig::default());
        assert!(configured_roots(&config).is_some());
        config.auth_info.exec = None;
        config.accept_invalid_certs = true;
        assert!(configured_roots(&config).is_none());
        config.accept_invalid_certs = false;
        config.root_cert_file = Some("/test/ca.pem".into());
        assert!(configured_roots(&config).is_none());
    }
}
