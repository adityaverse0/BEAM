use crate::crypto::cert::fingerprint_from_cert_der;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::WebPkiClientVerifier;
use rustls::{DigitallySignedStruct, DistinguishedName, Error, RootCertStore, SignatureScheme};
use std::collections::HashSet;
use std::fmt::{Debug, Formatter};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use x509_parser::nom::AsBytes;

/// Dynamic allowlist for mTLS client certificate fingerprints (uppercase SHA-256 hex).
///
/// When attached to [`CustomClientCertVerifier`], any peer whose certificate
/// fingerprint is not in `trusted_fingerprints` is rejected at the TLS
/// handshake boundary unless `pairing_active` is `true`.
#[derive(Clone, Debug)]
pub struct PeerTrustAllowlist {
    trusted_fingerprints: Arc<RwLock<HashSet<String>>>,
    pairing_active: Arc<AtomicBool>,
}

impl PeerTrustAllowlist {
    /// Creates an allowlist pre-populated with the given trusted fingerprints.
    pub fn new<I, S>(fingerprints: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let normalized = fingerprints
            .into_iter()
            .map(|fp| fp.as_ref().to_ascii_uppercase())
            .collect();
        Self {
            trusted_fingerprints: Arc::new(RwLock::new(normalized)),
            pairing_active: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns `true` if `fingerprint` (case-insensitive) is in the trusted set.
    pub fn is_trusted(&self, fingerprint: &str) -> bool {
        let normalized = fingerprint.to_ascii_uppercase();
        self.trusted_fingerprints
            .read()
            .expect("trusted_fingerprints lock poisoned")
            .contains(&normalized)
    }

    /// Adds a fingerprint to the trusted set (normalized to uppercase hex).
    pub fn add_trusted(&self, fingerprint: String) {
        self.trusted_fingerprints
            .write()
            .expect("trusted_fingerprints lock poisoned")
            .insert(fingerprint.to_ascii_uppercase());
    }

    /// Removes a fingerprint from the trusted set.
    pub fn remove_trusted(&self, fingerprint: &str) -> bool {
        let normalized = fingerprint.to_ascii_uppercase();
        self.trusted_fingerprints
            .write()
            .expect("trusted_fingerprints lock poisoned")
            .remove(&normalized)
    }

    /// Replaces the entire trusted fingerprint set.
    pub fn replace_trusted<I, S>(&self, fingerprints: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let normalized = fingerprints
            .into_iter()
            .map(|fp| fp.as_ref().to_ascii_uppercase())
            .collect();
        *self
            .trusted_fingerprints
            .write()
            .expect("trusted_fingerprints lock poisoned") = normalized;
    }

    /// Returns a snapshot of all currently trusted fingerprints.
    pub fn trusted_snapshot(&self) -> HashSet<String> {
        self.trusted_fingerprints
            .read()
            .expect("trusted_fingerprints lock poisoned")
            .clone()
    }

    /// Enables or disables pairing mode, temporarily allowing unknown valid
    /// client certificates to complete the TLS handshake to reach `/api/beam/v1/pair`.
    pub fn set_pairing_active(&self, active: bool) {
        self.pairing_active.store(active, Ordering::Release);
    }

    /// Returns whether pairing mode is currently active.
    pub fn is_pairing_active(&self) -> bool {
        self.pairing_active.load(Ordering::Acquire)
    }
}

/// Enables client certificate verification.
pub(crate) struct CustomClientCertVerifier {
    inner: Arc<dyn ClientCertVerifier>,

    /// Whether clients must present a certificate.
    /// Optional when the web pages are served: browsers have no client certificate.
    /// A certificate that is presented is always verified.
    mandatory: bool,

    /// Optional paired-device allowlist. When `None`, all valid self-signed
    /// certificates are accepted (legacy LocalSend behavior).
    allowlist: Option<PeerTrustAllowlist>,
}

impl CustomClientCertVerifier {
    #[cfg(test)]
    pub(crate) fn try_new(cert: &str, mandatory: bool) -> anyhow::Result<Self> {
        Self::try_new_with_allowlist(cert, mandatory, None)
    }

    pub(crate) fn try_new_with_allowlist(
        cert: &str,
        mandatory: bool,
        allowlist: Option<PeerTrustAllowlist>,
    ) -> anyhow::Result<Self> {
        // We add the certificate of the server itself just so that no "empty" error is returned.
        // We don't care about the authority of the certificate, just that it is valid.
        let mut root_cert_store = RootCertStore::empty();
        root_cert_store.add(PemObject::from_pem_slice(cert.as_bytes())?)?;

        Ok(Self {
            inner: WebPkiClientVerifier::builder(Arc::new(root_cert_store)).build()?,
            mandatory,
            allowlist,
        })
    }
}

impl Debug for CustomClientCertVerifier {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl ClientCertVerifier for CustomClientCertVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        self.mandatory
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        crate::crypto::cert::verify_cert_from_der(cert.as_bytes(), None).map_err(|e| {
            tracing::warn!("Client certificate verification failed: {e:#}");
            Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure)
        })?;

        if let Some(allowlist) = &self.allowlist {
            let fingerprint = fingerprint_from_cert_der(cert.as_bytes());
            if !allowlist.is_pairing_active() && !allowlist.is_trusted(&fingerprint) {
                tracing::warn!(
                    "Rejecting unpaired client certificate during TLS handshake: {fingerprint}"
                );
                return Err(Error::InvalidCertificate(
                    rustls::CertificateError::ApplicationVerificationFailure,
                ));
            }
        }

        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::cert::generate_self_signed;

    fn cert_der_from_pem(pem: &str) -> CertificateDer<'static> {
        CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()
    }

    #[test]
    fn allow_all_when_allowlist_absent() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let server_cert = generate_self_signed().unwrap();
        let client_cert = generate_self_signed().unwrap();
        let verifier = CustomClientCertVerifier::try_new(&server_cert.certificate_pem, true).unwrap();

        let result = verifier.verify_client_cert(
            &cert_der_from_pem(&client_cert.certificate_pem),
            &[],
            UnixTime::now(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn allowlist_rejects_untrusted_unless_pairing_active() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let server_cert = generate_self_signed().unwrap();
        let trusted = generate_self_signed().unwrap();
        let untrusted = generate_self_signed().unwrap();
        let allowlist = PeerTrustAllowlist::new([trusted.fingerprint.to_ascii_lowercase()]);

        let verifier = CustomClientCertVerifier::try_new_with_allowlist(
            &server_cert.certificate_pem,
            true,
            Some(allowlist.clone()),
        )
        .unwrap();

        assert!(verifier
            .verify_client_cert(
                &cert_der_from_pem(&trusted.certificate_pem),
                &[],
                UnixTime::now(),
            )
            .is_ok());

        assert!(verifier
            .verify_client_cert(
                &cert_der_from_pem(&untrusted.certificate_pem),
                &[],
                UnixTime::now(),
            )
            .is_err());

        allowlist.set_pairing_active(true);
        assert!(verifier
            .verify_client_cert(
                &cert_der_from_pem(&untrusted.certificate_pem),
                &[],
                UnixTime::now(),
            )
            .is_ok());

        allowlist.set_pairing_active(false);
        assert!(verifier
            .verify_client_cert(
                &cert_der_from_pem(&untrusted.certificate_pem),
                &[],
                UnixTime::now(),
            )
            .is_err());
    }
}
