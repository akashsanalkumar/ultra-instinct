//! Device identity and certificate-pinning TLS for LAN send.

// Same provider constructor as the HTTP and FTP clients (ring, no post-quantum key exchange needed on a LAN).
#![allow(deprecated)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, ring};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::Body;

pub fn fingerprint_of(cert: &CertificateDer<'_>) -> String {
    hex::encode(Sha256::digest(cert.as_ref()))
}

/// This device's long-lived certificate.
pub struct Identity {
    cert: CertificateDer<'static>,
    key: Vec<u8>,
    /// Lower-case hex SHA-256 of the certificate: the device id.
    pub fingerprint: String,
}

impl Identity {
    /// Load `send-cert.der` / `send-key.der` from `dir`, creating them on first use.
    pub fn load_or_create(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let (cert_path, key_path) = (dir.join("send-cert.der"), dir.join("send-key.der"));
        if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            let cert = CertificateDer::from(cert);
            let fingerprint = fingerprint_of(&cert);
            return Ok(Self { cert, key, fingerprint });
        }
        let ck = rcgen::generate_simple_self_signed(vec!["ultra-instinct.local".to_string()]).context("generate device certificate")?;
        let cert = ck.cert.der().clone();
        let key = ck.signing_key.serialize_der();
        std::fs::write(&cert_path, cert.as_ref())?;
        std::fs::write(&key_path, &key)?;
        let fingerprint = fingerprint_of(&cert);
        Ok(Self { cert, key, fingerprint })
    }

    pub fn acceptor(&self) -> anyhow::Result<TlsAcceptor> {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.clone()));
        let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(vec![self.cert.clone()], key)
            .context("build TLS server")?;
        Ok(TlsAcceptor::from(Arc::new(cfg)))
    }
}

/// Accepts exactly one certificate (by fingerprint), or any certificate while recording
/// what it saw so the caller can show it to the user.
#[derive(Debug)]
struct PinVerifier {
    expected: Option<String>,
    seen: Arc<Mutex<Option<String>>>,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = fingerprint_of(end_entity);
        *self.seen.lock().unwrap() = Some(fp.clone());
        match &self.expected {
            Some(e) if !e.eq_ignore_ascii_case(&fp) => {
                Err(rustls::Error::General("this device's certificate is not the one we discovered".into()))
            }
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Open an HTTPS connection to `address`. With `expected`, the peer must present that
/// certificate; without it, any certificate is accepted and returned in `seen`.
pub async fn connect(
    address: &str,
    expected: Option<String>,
) -> anyhow::Result<(hyper::client::conn::http1::SendRequest<Body>, Arc<Mutex<Option<String>>>)> {
    let provider = Arc::new(ring::default_provider());
    let seen = Arc::new(Mutex::new(None));
    let verifier = PinVerifier { expected, seen: seen.clone(), algs: provider.signature_verification_algorithms };
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    let tcp = tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(address))
        .await
        .with_context(|| format!("{address} did not answer"))?
        .with_context(|| format!("connect to {address}"))?;
    let _ = tcp.set_nodelay(true);
    let name = ServerName::try_from("ultra-instinct.local").unwrap();
    let tls = TlsConnector::from(Arc::new(cfg)).connect(name, tcp).await.context("secure connection failed")?;
    let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((sender, seen))
}
