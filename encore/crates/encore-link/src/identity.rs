//! Who a speaker is, and whether a certificate proves it.
//!
//! Every speaker makes its own certificate authority (CA) at its first start and signs its
//! server certificate with it. The server certificate is replaced whenever the speaker's name
//! or address changes, the CA stays. So the CA is what the app remembers.
//!
//! The names in the certificate are not compared with the address. They would prove nothing
//! more, because this CA only ever signs for this one speaker, and they are out of date from
//! the moment the router gives a running speaker another address.

use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::client::{verify_server_cert_signed_by_trust_anchor, Resumption};
use tokio_rustls::rustls::crypto::{
    ring, verify_tls12_signature, verify_tls13_signature, CryptoProvider,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::server::ParsedCertificate;
use tokio_rustls::rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
};

/// The CA certificate a speaker is recognised by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity(CertificateDer<'static>);

impl Identity {
    pub fn new(certificate: CertificateDer<'static>) -> Self {
        Self(certificate)
    }

    pub fn der(&self) -> &[u8] {
        &self.0
    }

    /// SHA-256 as browsers and certificate viewers show it.
    pub fn fingerprint(&self) -> String {
        let hex: Vec<String> = Sha256::digest(&self.0)
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        hex.join(":")
    }

    /// Does the certificate a server presents belong to this speaker?
    ///
    /// An error about dates means that it does, but not today. The library looks at the dates
    /// first, so somebody else's outdated certificate would pass for this speaker's.
    pub fn vouches_for(&self, presented: &CertificateDer, now: UnixTime) -> Result<(), Error> {
        let result = self.vouched_for(presented, now);
        if !result.as_ref().is_err_and(is_about_dates) {
            return result;
        }
        let (_, certificate) = x509_parser::parse_x509_certificate(presented)
            .map_err(|_| CertificateError::BadEncoding)?;
        let start = certificate.validity().not_before.timestamp();
        let start = Duration::from_secs(start.try_into().unwrap_or(0));
        match self.vouched_for(presented, UnixTime::since_unix_epoch(start)) {
            Ok(()) => result,
            // It ends before it starts. No speaker makes one like that, and the signature
            // has still not been looked at.
            Err(e) if is_about_dates(&e) => Err(CertificateError::UnknownIssuer.into()),
            Err(e) => Err(e),
        }
    }

    fn vouched_for(&self, presented: &CertificateDer, now: UnixTime) -> Result<(), Error> {
        let mut roots = RootCertStore::empty();
        roots.add(self.0.clone())?;
        verify_server_cert_signed_by_trust_anchor(
            &ParsedCertificate::try_from(presented)?,
            &roots,
            &[],
            now,
            ring::default_provider()
                .signature_verification_algorithms
                .all,
        )
    }
}

pub fn is_about_dates(error: &Error) -> bool {
    matches!(
        error,
        Error::InvalidCertificate(
            CertificateError::Expired
                | CertificateError::ExpiredContext { .. }
                | CertificateError::NotValidYet
                | CertificateError::NotValidYetContext { .. }
        )
    )
}

/// Whom to accept at the other end.
#[derive(Debug, Clone)]
pub enum Accept {
    /// Only the speaker with this identity.
    Only(Identity),
    /// Whoever answers, to find out who that is. Nothing may be sent over such a connection
    /// except the request for the CA certificate.
    AnyoneToIdentify,
}

pub fn tls_config(accept: Accept) -> Result<ClientConfig, Error> {
    let provider = Arc::new(ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier { accept, provider }))
        .with_no_client_auth();
    // A resumed session would skip the certificate.
    config.resumption = Resumption::disabled();
    Ok(config)
}

#[derive(Debug)]
struct Verifier {
    accept: Accept,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        presented: &CertificateDer,
        _intermediates: &[CertificateDer],
        _name: &ServerName,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if let Accept::Only(identity) = &self.accept {
            identity.vouches_for(presented, now)?;
        }
        Ok(ServerCertVerified::assertion())
    }

    // keep: the certificate alone is public. These two prove that the other end has its key.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
