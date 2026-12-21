//! TLS on macOS without the system's own certificate check.
//!
//! Security.framework fetches a missing issuer's certificate, and asks about revocation, at
//! addresses the server's certificate names, over the regular network: whoever runs a tracker
//! could learn the address Air hides. Here the roots the user's Mac trusts (the system's and those
//! added in Keychain Access) are read once, and the chain the server sends is checked against them
//! in this process. A server that leaves a part of its chain out is refused, as curl refuses it.

use std::{
    io,
    sync::{Arc, OnceLock},
};

use anyhow::Context;
use tokio::net::TcpStream;
use tokio_rustls::{
    TlsConnector,
    client::TlsStream,
    rustls::{
        ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature},
        pki_types::{CertificateDer, ServerName, UnixTime},
    },
};

/// The roots this Mac trusts. Read on first use: it takes a moment.
fn roots() -> &'static [CertificateDer<'static>] {
    static ROOTS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let found = rustls_native_certs::load_native_certs();
        for e in &found.errors {
            tracing::warn!("Could not read a trusted certificate: {e}");
        }
        found.certs
    })
}

pub(crate) fn for_reqwest() -> Vec<reqwest::Certificate> {
    roots()
        .iter()
        .filter_map(|c| reqwest::Certificate::from_der(c).ok())
        .collect()
}

fn config(insecure: bool) -> anyhow::Result<Arc<ClientConfig>> {
    static CHECKED: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    static UNCHECKED: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let kept = if insecure { &UNCHECKED } else { &CHECKED };
    if let Some(config) = kept.get() {
        return Ok(config.clone());
    }
    let provider = Arc::new(aws_lc_rs::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .context("error creating TLS connector")?;
    let config = if insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
            .with_no_client_auth()
    } else {
        let mut store = RootCertStore::empty();
        store.add_parsable_certificates(roots().iter().cloned());
        builder.with_root_certificates(store).with_no_client_auth()
    };
    Ok(kept.get_or_init(|| Arc::new(config)).clone())
}

/// A TLS connection over `stream` to the server called `host` (a name or an IP address).
pub(crate) fn connect(
    host: &str,
    stream: TcpStream,
    insecure: bool,
) -> anyhow::Result<impl Future<Output = io::Result<TlsStream<TcpStream>>> + Send + use<>> {
    let name = ServerName::try_from(host.to_owned())
        .with_context(|| format!("invalid server name {host:?}"))?;
    let connector = TlsConnector::from(config(insecure)?);
    Ok(async move { connector.connect(name, stream).await })
}

/// "Accept invalid tracker certificates" of the settings: the connection is encrypted, whoever
/// the other end is.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
