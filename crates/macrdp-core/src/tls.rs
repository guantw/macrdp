//! TLS certificate generation and management

use anyhow::{Context, Result};
use ironrdp_server::{
    tokio_rustls::{
        rustls::{
            pki_types::CertificateDer,
            server::{ClientHello, ResolvesServerCert},
            sign::CertifiedKey,
        },
        TlsAcceptor,
    },
    TlsIdentityCtx,
};
use rcgen::{CertificateParams, DistinguishedName, KeyPair};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use time::{Duration, OffsetDateTime};
use x509_cert::{der::Decode, Certificate};

use crate::config::config_dir;

fn self_signed(key: &KeyPair, now: SystemTime) -> Result<rcgen::Certificate> {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(rcgen::DnType::CommonName, "macrdp");
    dn.push(rcgen::DnType::OrganizationName, "macrdp");
    params.distinguished_name = dn;

    params.not_before = OffsetDateTime::from(now);
    params.not_after = params.not_before + Duration::days(365);
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&rand::random::<[u8; 16]>()));

    params.subject_alt_names = vec![
        rcgen::SanType::DnsName("localhost".try_into()?),
        rcgen::SanType::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
    ];

    Ok(params.self_signed(key)?)
}

/// Generate a self-signed certificate and write PEM files.
pub fn generate_self_signed_cert(cert_path: &Path, key_path: &Path) -> Result<()> {
    let key_pair = KeyPair::generate()?;
    let cert = self_signed(&key_pair, SystemTime::now())?;

    for path in [cert_path, key_path] {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
    }

    fs::write(cert_path, cert.pem())?;
    fs::write(key_path, key_pair.serialize_pem())?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(key_path, fs::Permissions::from_mode(0o600))?;
    }

    tracing::info!(
        ?cert_path,
        ?key_path,
        "Generated self-signed TLS certificate"
    );
    Ok(())
}

/// Ensure TLS cert and key files exist. Generate if missing.
pub fn ensure_tls_files(
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> Result<(PathBuf, PathBuf)> {
    let tls_dir = config_dir().join("tls");
    let cert = cert_path
        .map(PathBuf::from)
        .unwrap_or_else(|| tls_dir.join("cert.pem"));
    let key = key_path
        .map(PathBuf::from)
        .unwrap_or_else(|| tls_dir.join("key.pem"));

    match (cert.try_exists()?, key.try_exists()?) {
        (true, true) => {}
        (false, true) if cert_path.is_none() && key_path.is_none() => {
            let signer = KeyPair::from_pem(&fs::read_to_string(&key)?)?;
            fs::write(&cert, self_signed(&signer, SystemTime::now())?.pem())?;
        }
        _ => generate_self_signed_cert(&cert, &key)
            .context("Failed to generate self-signed certificate")?,
    }

    Ok((cert, key))
}

#[derive(Debug)]
struct ActiveCertificate {
    der: CertificateDer<'static>,
    expires: Option<SystemTime>,
    resolver: Arc<dyn ResolvesServerCert>,
}

#[derive(Debug)]
struct DefaultCertificate {
    cert_path: PathBuf,
    key_path: PathBuf,
    active: Mutex<ActiveCertificate>,
}

impl DefaultCertificate {
    fn current(&self, now: SystemTime) -> Result<Arc<dyn ResolvesServerCert>> {
        let mut active = self.active.lock().unwrap();
        if active.expires.is_some_and(|end| now > end) {
            let mut identity = TlsIdentityCtx::init_from_paths(&self.cert_path, &self.key_path)?;
            // CredSSP retains the public key selected at startup. Never adopt a
            // different on-disk identity behind its back.
            if identity.certs.as_slice() != std::slice::from_ref(&active.der)
                || self.cert_path.is_symlink()
                || self.key_path.is_symlink()
            {
                tracing::warn!("Leaving replaced TLS identity unchanged");
                active.expires = None;
                return Ok(Arc::clone(&active.resolver));
            }
            let old = Certificate::from_der(&active.der)?.tbs_certificate;
            let Ok(key) = KeyPair::try_from(&identity.priv_key) else {
                active.expires = None;
                return Ok(Arc::clone(&active.resolver));
            };
            let renewed = self_signed(&key, now)?;
            let mut template = Certificate::from_der(renewed.der())?.tbs_certificate;
            let expires = template.validity.not_after.to_system_time();
            // Match the complete app-generated profile, including the public key.
            // Validity and serial differ between issuances, including legacy files.
            template.validity = old.validity;
            template.serial_number = old.serial_number.clone();
            if template != old {
                tracing::warn!("Leaving externally managed or replaced TLS certificate unchanged");
                active.expires = None;
            } else {
                identity.certs[0] = renewed.der().clone();
                let acceptor = identity.make_acceptor()?;
                let mut temp = tempfile::NamedTempFile::new_in(self.cert_path.parent().unwrap())?;
                temp.write_all(renewed.pem().as_bytes())?;
                temp.persist(&self.cert_path)?;
                active.der = renewed.der().clone();
                active.resolver = Arc::clone(&acceptor.config().cert_resolver);
                active.expires = Some(expires);
                tracing::info!("Renewed the default TLS certificate with the existing key");
            }
        }
        Ok(Arc::clone(&active.resolver))
    }
}

impl ResolvesServerCert for DefaultCertificate {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // A long-running service may cross the expiry between two connections.
        match self.current(SystemTime::now()) {
            Ok(resolver) => resolver.resolve(hello),
            Err(error) => {
                tracing::error!(%error, "Failed to renew the default TLS certificate");
                None
            }
        }
    }
}

pub(crate) fn server_identity(
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> Result<(TlsAcceptor, Vec<u8>)> {
    let (cert, key) = ensure_tls_files(cert_path, key_path)?;
    let identity = TlsIdentityCtx::init_from_paths(&cert, &key)?;
    let acceptor = identity.make_acceptor()?;
    if cert_path.is_some()
        || key_path.is_some()
        || identity.certs.len() != 1
        || cert.is_symlink()
        || key.is_symlink()
    {
        return Ok((acceptor, identity.pub_key));
    }
    let mut config = acceptor.config().as_ref().clone();
    let end = Certificate::from_der(&identity.certs[0])?
        .tbs_certificate
        .validity
        .not_after;
    let resolver = DefaultCertificate {
        cert_path: cert,
        key_path: key,
        active: Mutex::new(ActiveCertificate {
            der: identity.certs[0].clone(),
            expires: Some(end.to_system_time()),
            resolver: config.cert_resolver,
        }),
    };
    resolver.current(SystemTime::now())?;
    config.cert_resolver = Arc::new(resolver);
    Ok((TlsAcceptor::from(Arc::new(config)), identity.pub_key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_generate_self_signed_cert() {
        let dir = TempDir::new().unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");

        generate_self_signed_cert(&cert_path, &key_path).unwrap();

        assert!(cert_path.exists());
        assert!(key_path.exists());

        let cert_content = fs::read_to_string(&cert_path).unwrap();
        assert!(cert_content.contains("BEGIN CERTIFICATE"));

        let key_content = fs::read_to_string(&key_path).unwrap();
        assert!(key_content.contains("BEGIN PRIVATE KEY"));
    }

    #[test]
    fn renews_legacy_certificate_only_after_expiry_and_keeps_credssp_key() {
        let dir = TempDir::new().unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        let key = KeyPair::generate().unwrap();
        let mut params = self_signed(&key, SystemTime::now())
            .unwrap()
            .params()
            .clone();
        params.not_before = CertificateParams::default().not_before;
        params.not_after = rcgen::date_time_ymd(2027, 3, 24);
        params.serial_number = None;
        let end = SystemTime::from(params.not_after);
        let legacy = params.self_signed(&key).unwrap();
        fs::write(&cert_path, legacy.pem()).unwrap();
        fs::write(&key_path, key.serialize_pem()).unwrap();
        let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).unwrap();
        let active = DefaultCertificate {
            cert_path: cert_path.clone(),
            key_path: key_path.clone(),
            active: Mutex::new(ActiveCertificate {
                der: legacy.der().clone(),
                expires: Some(end),
                resolver: Arc::clone(&identity.make_acceptor().unwrap().config().cert_resolver),
            }),
        };
        let before = active.current(end).unwrap();
        assert_eq!(fs::read_to_string(&cert_path).unwrap(), legacy.pem());
        let now = end + std::time::Duration::from_secs(1);
        let after = active.current(now).unwrap();
        assert!(!Arc::ptr_eq(&before, &after));
        assert!(Arc::ptr_eq(&after, &active.current(now).unwrap()));
        let updated = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).unwrap();
        assert_eq!(updated.pub_key, identity.pub_key);
        assert!(fs::read_to_string(&key_path).unwrap() == key.serialize_pem());
        let validity = Certificate::from_der(&updated.certs[0])
            .unwrap()
            .tbs_certificate
            .validity;
        assert_eq!(
            validity.not_after.to_system_time(),
            now + Duration::days(365)
        );
    }

    #[test]
    fn test_ensure_tls_files_creates_when_missing() {
        let dir = TempDir::new().unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("private/key.pem");

        let (c, k) = ensure_tls_files(Some(&cert_path), Some(&key_path)).unwrap();
        assert_eq!(c, cert_path);
        assert_eq!(k, key_path);
        assert!(cert_path.exists());
    }
}
