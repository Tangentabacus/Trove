//! Deciding whether this is the right server (docs/keys.md §7).

use crate::lock;
use rustls::{
    ClientConfig, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, ring as provider},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use rustls_platform_verifier::Verifier;
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

/// How a server is recognised, settled when pairing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// By its public key: the SHA-256 in base64url.
    Pin(String),
    /// By a certificate that this computer trusts for the server's name.
    Public,
}

/// SHA-256 of a certificate's public key structure, in base64url without padding.
pub fn pin_of(cert: &[u8]) -> Option<String> {
    let digest = ring::digest::digest(&ring::digest::SHA256, trove_core::cert::public_key(cert)?);
    Some(trove_core::cert::base64url(digest.as_ref()))
}

#[derive(Debug)]
pub struct Judge {
    trust: Mutex<Trust>,
    /// The last server that was not the right one had this key.
    stranger: Mutex<Option<String>>,
    /// The server changed from its own certificate to a publicly trusted one.
    pub changed: AtomicBool,
    public: Option<Verifier>,
    provider: Arc<CryptoProvider>,
}

impl Judge {
    // `ring` lacks a post-quantum key exchange, and builds everywhere that Trove has to run.
    #[allow(deprecated)]
    pub fn new(trust: Trust) -> Arc<Judge> {
        let provider = Arc::new(provider::default_provider());
        Arc::new(Judge {
            trust: Mutex::new(trust),
            stranger: Mutex::default(),
            changed: AtomicBool::new(false),
            public: Verifier::new(provider.clone()).ok(),
            provider,
        })
    }
    pub fn trust(&self) -> Trust {
        lock(&self.trust).clone()
    }
    /// The key of the server that was refused, if the last attempt ended that way.
    pub fn stranger(&self) -> Option<String> {
        lock(&self.stranger).clone()
    }
    pub fn config(self: &Arc<Judge>) -> ClientConfig {
        ClientConfig::builder_with_provider(self.provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("the provider has TLS 1.3")
            .dangerous()
            .with_custom_certificate_verifier(self.clone())
            .with_no_client_auth()
    }
}

impl ServerCertVerifier for Judge {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let pin = pin_of(cert);
        let trust = self.trust();
        if let Trust::Pin(want) = &trust
            && pin.as_ref() == Some(want)
        {
            *lock(&self.stranger) = None;
            return Ok(ServerCertVerified::assertion());
        }
        let publicly = match &self.public {
            Some(v) => v.verify_server_cert(cert, chain, name, ocsp, now),
            None => Err(rustls::Error::General("this computer cannot check certificates".into())),
        };
        match publicly {
            Ok(v) => {
                if trust != Trust::Public {
                    *lock(&self.trust) = Trust::Public;
                    self.changed.store(true, Ordering::Relaxed);
                }
                *lock(&self.stranger) = None;
                Ok(v)
            }
            Err(e) => {
                *lock(&self.stranger) = Some(pin.unwrap_or_default());
                Err(e)
            }
        }
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 is required".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}
