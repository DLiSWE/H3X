//! TLS setup for both ends: loading PEM certificates and keys, choosing trust
//! roots, and generating a self-signed certificate for development.

use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rustls::{Certificate, OwnedTrustAnchor, PrivateKey, RootCertStore};

use crate::protocol::ALPN;

/// A freshly generated self-signed certificate and its key, both PEM.
pub struct SelfSigned {
    pub cert_pem: String,
    pub key_pem: String,
}

/// Generate a self-signed certificate valid for `hosts` (DNS names or IP
/// addresses). For development and tests: clients must be given the
/// certificate itself as their CA.
pub fn self_signed(hosts: &[String]) -> Result<SelfSigned> {
    if hosts.is_empty() {
        bail!("a certificate needs at least one host name or IP address");
    }

    // IP addresses must go in as IP subject-alternative names, or clients
    // connecting by address will not accept the certificate.
    let mut params = rcgen::CertificateParams::default();
    params.subject_alt_names = hosts
        .iter()
        .map(|host| match host.parse::<std::net::IpAddr>() {
            Ok(ip) => rcgen::SanType::IpAddress(ip),
            Err(_) => rcgen::SanType::DnsName(host.clone()),
        })
        .collect();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "h3x self-signed");

    let cert = rcgen::Certificate::from_params(params)
        .context("failed to generate a self-signed certificate")?;
    Ok(SelfSigned {
        cert_pem: cert.serialize_pem()?,
        key_pem: cert.serialize_private_key_pem(),
    })
}

/// Parse every certificate in a PEM document.
pub fn parse_certs(pem: &[u8]) -> Result<Vec<Certificate>> {
    let certs =
        rustls_pemfile::certs(&mut BufReader::new(pem)).context("malformed certificate PEM")?;
    if certs.is_empty() {
        bail!("no certificates found (expected a PEM `CERTIFICATE` block)");
    }
    Ok(certs.into_iter().map(Certificate).collect())
}

/// Parse the first private key (PKCS#8, PKCS#1 RSA or SEC1 EC) in a PEM document.
pub fn parse_key(pem: &[u8]) -> Result<PrivateKey> {
    let mut reader = BufReader::new(pem);
    loop {
        match rustls_pemfile::read_one(&mut reader).context("malformed private key PEM")? {
            Some(
                rustls_pemfile::Item::PKCS8Key(key)
                | rustls_pemfile::Item::RSAKey(key)
                | rustls_pemfile::Item::ECKey(key),
            ) => return Ok(PrivateKey(key)),
            Some(_) => continue,
            None => bail!("no private key found (expected a PEM `PRIVATE KEY` block)"),
        }
    }
}

pub fn load_certs(path: &Path) -> Result<Vec<Certificate>> {
    let pem = std::fs::read(path)
        .with_context(|| format!("cannot read certificate file {}", path.display()))?;
    parse_certs(&pem).with_context(|| format!("in {}", path.display()))
}

pub fn load_key(path: &Path) -> Result<PrivateKey> {
    let pem = std::fs::read(path)
        .with_context(|| format!("cannot read private key file {}", path.display()))?;
    parse_key(&pem).with_context(|| format!("in {}", path.display()))
}

/// TLS 1.3 server settings for the given certificate chain and key.
pub fn server_crypto(certs: Vec<Certificate>, key: PrivateKey) -> Result<rustls::ServerConfig> {
    let mut crypto = rustls::ServerConfig::builder()
        .with_safe_default_cipher_suites()
        .with_safe_default_kx_groups()
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| anyhow!("TLS setup failed: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("the certificate and private key do not form a usable pair")?;
    crypto.alpn_protocols = vec![ALPN.to_vec()];
    Ok(crypto)
}

/// Which certificate authorities a client trusts to identify the server.
#[derive(Debug, Clone, Default)]
pub enum Roots {
    /// The public web PKI roots (Mozilla's set). For servers with a
    /// certificate from a public CA.
    #[default]
    WebPki,
    /// Certificates in this PEM file. For a private CA or a self-signed
    /// server certificate.
    File(PathBuf),
    /// Certificates in this PEM text.
    Pem(Vec<u8>),
}

/// TLS 1.3 client settings trusting `roots`.
pub fn client_crypto(roots: &Roots) -> Result<rustls::ClientConfig> {
    let mut store = RootCertStore::empty();
    match roots {
        Roots::WebPki => {
            store.add_trust_anchors(webpki_roots::TLS_SERVER_ROOTS.iter().map(|ta| {
                OwnedTrustAnchor::from_subject_spki_name_constraints(
                    ta.subject,
                    ta.spki,
                    ta.name_constraints,
                )
            }));
        }
        Roots::File(path) => add_roots(&mut store, load_certs(path)?)?,
        Roots::Pem(pem) => add_roots(&mut store, parse_certs(pem)?)?,
    }

    let mut crypto = rustls::ClientConfig::builder()
        .with_safe_default_cipher_suites()
        .with_safe_default_kx_groups()
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| anyhow!("TLS setup failed: {e}"))?
        .with_root_certificates(store)
        .with_no_client_auth();
    crypto.alpn_protocols = vec![ALPN.to_vec()];
    Ok(crypto)
}

fn add_roots(store: &mut RootCertStore, certs: Vec<Certificate>) -> Result<()> {
    for cert in &certs {
        store
            .add(cert)
            .map_err(|e| anyhow!("unusable CA certificate: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_certificate_loads_on_both_ends() {
        let generated = self_signed(&["localhost".into(), "127.0.0.1".into()]).unwrap();

        let certs = parse_certs(generated.cert_pem.as_bytes()).unwrap();
        let key = parse_key(generated.key_pem.as_bytes()).unwrap();
        let server = server_crypto(certs, key).unwrap();
        assert_eq!(server.alpn_protocols, [ALPN.to_vec()]);

        client_crypto(&Roots::Pem(generated.cert_pem.into_bytes())).unwrap();
        client_crypto(&Roots::WebPki).unwrap();
    }

    #[test]
    fn mismatched_or_missing_material_is_reported() {
        let a = self_signed(&["localhost".into()]).unwrap();

        assert!(parse_certs(b"not a pem").is_err());
        assert!(parse_key(a.cert_pem.as_bytes()).is_err()); // a cert is not a key
        assert!(parse_certs(a.key_pem.as_bytes()).is_err()); // a key is not a cert
        assert!(load_certs(Path::new("definitely/not/here.pem")).is_err());
        assert!(self_signed(&[]).is_err());
    }
}
