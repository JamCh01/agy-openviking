//! Which servers `ov-agy` trusts over TLS: those whose certificate leads to a trusted root, and
//! those that present a certificate the user trusts itself.

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{verify_server_name, WebPkiServerVerifier};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
};

use crate::config::ResolvedConfig;

/// The TLS settings of an HTTP client that trusts the bundled Mozilla roots and `own`, the
/// certificates that the user or the operating system adds to them.
///
/// # Errors
///
/// The verifier or the protocol versions cannot be set up, which no input leads to.
pub fn client_config(own: Vec<CertificateDer<'static>>) -> Result<ClientConfig, String> {
    let provider = Arc::new(default_provider());
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // System stores hold certificates that are too old to be read; the others count.
    roots.add_parsable_certificates(own.iter().cloned());
    let webpki = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .map_err(|err| err.to_string())?;
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| err.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier { webpki, own }))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// The certificates of the extra CA bundle; empty when none is configured.
///
/// # Errors
///
/// The configured file cannot be read or holds no certificate that can be used.
pub fn extra_certificates(cfg: &ResolvedConfig) -> Result<Vec<CertificateDer<'static>>, String> {
    let Some(path) = cfg.ca_certs.as_ref() else {
        return Ok(Vec::new());
    };
    let pem =
        std::fs::read(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let mut certs = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("{} is not a PEM bundle: {err}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("{} holds no PEM certificate", path.display()));
    }
    certs.retain(|cert| RootCertStore::empty().add(cert.clone()).is_ok());
    if certs.is_empty() {
        return Err(format!("no certificate in {} can be read", path.display()));
    }
    Ok(certs)
}

/// The usual checks, and one certificate more that passes them.
///
/// webpki refuses a certificate that is marked as a CA when a server presents it as its own,
/// whatever the trust store holds. `openssl req -x509` marks every certificate it makes, so a
/// server with a plain self-signed one could never be trusted. OpenSSL, and with it curl and
/// Node, takes such a certificate once the user trusts it. So does this verifier, for the hosts
/// that the certificate names and within its dates.
#[derive(Debug)]
struct Verifier {
    webpki: Arc<WebPkiServerVerifier>,
    own: Vec<CertificateDer<'static>>,
}

/// webpki looks at the dates before it looks at the mark, so they are right when it says this.
fn refused_as_ca(err: &Error) -> bool {
    matches!(err, Error::InvalidCertificate(CertificateError::Other(reason))
        if reason.to_string() == "CaUsedAsEndEntity")
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let checked = self.webpki.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );
        match checked {
            Err(err) if refused_as_ca(&err) && self.own.contains(end_entity) => {
                verify_server_name(&ParsedCertificate::try_from(end_entity)?, server_name)?;
                Ok(ServerCertVerified::assertion())
            }
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}
