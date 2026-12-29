//! TLS for FTP, S3 and WebDAV: the system's trust settings, plus certificates the user has accepted by hand.

use std::{
    collections::{HashSet, VecDeque},
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, NamedGroup, OtherError, SignatureScheme,
    SupportedCipherSuite,
    client::{
        ClientSessionStore, KeyShareSelection, KeyShareSelector, Resumption,
        Tls12ClientSessionValue, Tls13ClientSessionValue,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{SupportedKxGroup, aws_lc_rs},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use sha2::{Digest, Sha256};
use starport_text::text;
use tokio::io::BufReader;
use tokio_rustls::{TlsConnector, client::TlsStream};

use crate::{Error, ErrorKind, Interaction, Result, TrustDecision, TrustQuestion, route::Socket};

/// Buffers reads from the underlying TCP socket so rustls's 4 KiB deframer reads don't issue a
/// syscall every 4 KiB on high-throughput downloads.
pub(crate) const READ_BUFFER: usize = 256 * 1024;
/// rustls defaults to a 64 KiB send/receive buffer limit; raising it lets uploads batch many TLS
/// records per socket write.
const TLS_BUFFER_LIMIT: usize = 512 * 1024;

#[derive(Debug)]
pub struct Verifier {
    system: rustls_platform_verifier::Verifier,
    /// By the user, each for one host only.
    accepted: Mutex<HashSet<(ServerName<'static>, [u8; 32])>>,
}

/// A certificate that the system does not trust. It is part of the error that the handshake fails
/// with, so that it cannot be mistaken for the reason why another connection failed.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{problem}")]
pub struct Refusal {
    name: ServerName<'static>,
    digest: [u8; 32],
    problem: String,
}

impl Refusal {
    /// The certificate that made this handshake fail, if that is what happened.
    pub fn behind(error: &io::Error) -> Option<&Self> {
        match error.get_ref()?.downcast_ref()? {
            rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(cause))) => {
                cause.downcast_ref()
            }
            _ => None,
        }
    }

    fn fingerprint(&self) -> String {
        let bytes: Vec<String> = self.digest.iter().map(|b| format!("{b:02X}")).collect();
        bytes.join(":")
    }
}

impl Verifier {
    /// Leaves it to the user whether to trust the certificate anyway. If so, the next handshake
    /// with this host accepts it.
    pub async fn ask(
        &self,
        refusal: Refusal,
        host: &str,
        interaction: &dyn Interaction,
    ) -> Result<()> {
        let question = TrustQuestion::Certificate {
            host: host.to_owned(),
            fingerprint: refusal.fingerprint(),
            problem: refusal.problem.clone(),
        };
        if interaction.trust(question).await == TrustDecision::Reject {
            return Err(Error::new(
                ErrorKind::Untrusted,
                text!(
                    "the certificate of {host} was not accepted ({problem})",
                    problem = refusal.problem
                ),
            ));
        }
        self.accepted.lock().unwrap().insert((refusal.name, refusal.digest));
        Ok(())
    }
}

/// Key exchange groups in preference order: hybrid post-quantum first, then standalone ML-KEM,
/// falling back to classical ECDHE only on hosts that do not support any post-quantum group.
const KX_GROUPS: &[&dyn SupportedKxGroup] = &[
    aws_lc_rs::kx_group::X25519MLKEM768,
    aws_lc_rs::kx_group::SECP256R1MLKEM768,
    aws_lc_rs::kx_group::SECP384R1MLKEM1024,
    aws_lc_rs::kx_group::MLKEM1024,
    aws_lc_rs::kx_group::MLKEM768,
    aws_lc_rs::kx_group::X25519,
    aws_lc_rs::kx_group::SECP384R1,
    aws_lc_rs::kx_group::SECP256R1,
];

/// Cipher suites in preference order: 256-bit AEAD suites first for 128-bit post-quantum
/// symmetric security, falling back to 128-bit AES-GCM only when a host does not support them.
const CIPHER_SUITES: &[SupportedCipherSuite] = &[
    // TLS 1.3
    aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384,
    aws_lc_rs::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256,
    // TLS 1.2
    aws_lc_rs::cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
    aws_lc_rs::cipher_suite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
    aws_lc_rs::cipher_suite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
    aws_lc_rs::cipher_suite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
    aws_lc_rs::cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
    aws_lc_rs::cipher_suite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
];

/// Whether `group` provides post-quantum key exchange.
///
/// `rustls 0.23.49`'s `NamedGroup::post_quantum_secure()` omits `secp384r1MLKEM1024`, which would
/// cause rustls's built-in `PostQuantumAndClassical` selector to send two PQ key shares and no
/// classical fallback share when `SECP384R1MLKEM1024` precedes classical groups.
fn is_post_quantum_group(group: NamedGroup) -> bool {
    group.post_quantum_secure() || group == NamedGroup::secp384r1MLKEM1024
}

/// Sends one post-quantum key share (`X25519MLKEM768`) alongside one classical fallback share
/// (`X25519`, reused from the hybrid share at zero extra cost), unless a server hint is cached.
#[derive(Debug)]
struct PreferPostQuantumKeyShares;

impl KeyShareSelector for PreferPostQuantumKeyShares {
    fn select_key_shares(
        &self,
        hint: Option<usize>,
        supported: &[&'static dyn SupportedKxGroup],
    ) -> KeyShareSelection {
        if let Some(hint) = hint {
            return KeyShareSelection::new().with(hint);
        }
        let mut selection = KeyShareSelection::new();
        if let Some(index) = supported.iter().position(|group| is_post_quantum_group(group.name()))
        {
            selection.insert(index);
        }
        if let Some(index) = supported.iter().position(|group| !is_post_quantum_group(group.name()))
        {
            selection.insert(index);
        }
        selection
    }
}

pub fn config() -> Result<(ClientConfig, Arc<Verifier>)> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = KX_GROUPS.to_vec();
    provider.cipher_suites = CIPHER_SUITES.to_vec();
    let provider = Arc::new(provider);
    let failed = |e: rustls::Error| {
        Error::new(ErrorKind::Unsupported, text!("cannot set up TLS: {error}", error = e))
    };
    let verifier = Arc::new(Verifier {
        system: rustls_platform_verifier::Verifier::new(provider.clone()).map_err(failed)?,
        accepted: Mutex::default(),
    });
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(failed)?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    config.kx_selector = &PreferPostQuantumKeyShares;
    Ok((config, verifier))
}

/// For one control connection and its data connections, which many servers refuse unless they
/// resume the TLS session of just that control connection. So sessions must be remembered, but not
/// be mixed up with those of other connections to the same server. Shares the server's preferred
/// key-exchange group hint across control connections so extra connections avoid a
/// HelloRetryRequest round trip.
pub fn with_own_sessions(
    config: &ClientConfig,
    group: Arc<Mutex<Option<NamedGroup>>>,
) -> (Arc<ClientConfig>, Arc<OwnSessions>) {
    let sessions = Arc::new(OwnSessions {
        group,
        session: Mutex::default(),
        tickets: Mutex::default(),
        had_session: AtomicBool::new(false),
    });
    let mut config = config.clone();
    config.resumption = Resumption::store(sessions.clone());
    (Arc::new(config), sessions)
}

/// What it takes to resume the session of one connection.
///
/// With TLS 1.3, that is a ticket, and each is only good for one more connection. Servers usually send
/// another one then, but ProFTPD does not if that connection is for an upload.
#[derive(Debug, Default)]
pub struct OwnSessions {
    group: Arc<Mutex<Option<NamedGroup>>>,
    session: Mutex<Option<Tls12ClientSessionValue>>,
    tickets: Mutex<VecDeque<Tls13ClientSessionValue>>,
    had_session: AtomicBool,
}

impl OwnSessions {
    const MOST_TICKETS: usize = 8;

    pub fn can_resume(&self) -> bool {
        !self.tickets.lock().unwrap().is_empty() || self.session.lock().unwrap().is_some()
    }

    pub fn had_session(&self) -> bool {
        self.had_session.load(Ordering::Acquire)
    }
}

/// There is only one server, so its name does not matter.
impl ClientSessionStore for OwnSessions {
    fn set_kx_hint(&self, _: ServerName<'static>, group: NamedGroup) {
        *self.group.lock().unwrap() = Some(group);
    }
    fn kx_hint(&self, _: &ServerName<'_>) -> Option<NamedGroup> {
        *self.group.lock().unwrap()
    }
    fn set_tls12_session(&self, _: ServerName<'static>, session: Tls12ClientSessionValue) {
        self.had_session.store(true, Ordering::Release);
        *self.session.lock().unwrap() = Some(session);
    }
    fn tls12_session(&self, _: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        self.session.lock().unwrap().clone()
    }
    fn remove_tls12_session(&self, _: &ServerName<'static>) {
        *self.session.lock().unwrap() = None;
    }
    fn insert_tls13_ticket(&self, _: ServerName<'static>, ticket: Tls13ClientSessionValue) {
        self.had_session.store(true, Ordering::Release);
        let mut tickets = self.tickets.lock().unwrap();
        if tickets.len() == Self::MOST_TICKETS {
            tickets.pop_front();
        }
        tickets.push_back(ticket);
    }
    fn take_tls13_ticket(&self, _: &ServerName<'static>) -> Option<Tls13ClientSessionValue> {
        self.tickets.lock().unwrap().pop_back()
    }
}

/// Only reads are buffered, since rustls already batches encrypted records before writing them.
pub type BufferedTlsStream = TlsStream<BufReader<Socket>>;

pub async fn connect(
    config: Arc<ClientConfig>,
    host: &str,
    stream: Socket,
) -> io::Result<BufferedTlsStream> {
    connect_with_read_buffer(config, host, stream, READ_BUFFER).await
}

pub async fn connect_with_read_buffer(
    config: Arc<ClientConfig>,
    host: &str,
    stream: Socket,
    read_buffer: usize,
) -> io::Result<BufferedTlsStream> {
    let name = ServerName::try_from(host.to_owned())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let stream = BufReader::with_capacity(read_buffer.max(4096), stream);
    let mut tls = TlsConnector::from(config).connect(name, stream).await?;
    let conn = tls.get_mut().1;
    conn.set_buffer_limit(Some(TLS_BUFFER_LIMIT));
    tracing::debug!(
        host,
        version = ?conn.protocol_version(),
        kx_group = ?conn.negotiated_key_exchange_group().map(|g| g.name()),
        cipher = ?conn.negotiated_cipher_suite().map(|s| s.suite()),
        "tls connected"
    );
    Ok(tls)
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = {
            let accepted = self.accepted.lock().unwrap();
            if accepted.is_empty() {
                None
            } else {
                let digest: [u8; 32] = Sha256::digest(certificate).into();
                if accepted.contains(&(name.to_owned(), digest)) {
                    return Ok(ServerCertVerified::assertion());
                }
                Some(digest)
            }
        };
        let error =
            match self.system.verify_server_cert(certificate, intermediates, name, ocsp, now) {
                Ok(verified) => return Ok(verified),
                Err(error) => error,
            };
        let digest = digest.unwrap_or_else(|| Sha256::digest(certificate).into());
        let identity = (name.to_owned(), digest);
        if self.accepted.lock().unwrap().contains(&identity) {
            return Ok(ServerCertVerified::assertion());
        }
        let (name, digest) = identity;
        let refusal = Refusal { name, digest, problem: error.to_string() };
        Err(CertificateError::Other(OtherError(Arc::new(refusal))).into())
    }

    // Accepting a certificate by hand only waives the question of who issued it. The server must
    // still prove that it holds the private key.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.system.verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.system.verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let mut schemes = self.system.supported_verify_schemes();
        // Prefer post-quantum ML-DSA certificates when a host offers them, falling back to
        // classical schemes otherwise.
        schemes.sort_by_key(|scheme| match *scheme {
            SignatureScheme::ML_DSA_87 => 0,
            SignatureScheme::ML_DSA_65 => 1,
            SignatureScheme::ML_DSA_44 => 2,
            _ => 3,
        });
        schemes
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use tokio::net::TcpStream;

    use super::*;
    use crate::{Secret, SecretRequest};

    struct Trusting;

    #[async_trait]
    impl Interaction for Trusting {
        async fn secret(&self, _: SecretRequest) -> Option<Secret> {
            None
        }

        async fn trust(&self, _: TrustQuestion) -> TrustDecision {
            TrustDecision::Once
        }
    }

    /// Looks at a certificate the way a handshake does, and returns what it fails with.
    fn check(verifier: &Verifier, certificate: &[u8], host: &str) -> io::Result<()> {
        let name = ServerName::try_from(host).unwrap();
        verifier
            .verify_server_cert(&certificate.into(), &[], &name, &[], UnixTime::now())
            .map(drop)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    #[tokio::test]
    async fn certificates_are_accepted_for_one_host_only() {
        let (_, verifier) = config().unwrap();
        let accept = async |certificate: &[u8], host: &str| {
            let error = check(&verifier, certificate, host).unwrap_err();
            let refusal = Refusal::behind(&error).unwrap().clone();
            verifier.ask(refusal, host, &Trusting).await.unwrap();
        };
        accept(b"one", "a.test").await;
        check(&verifier, b"one", "a.test").unwrap();
        check(&verifier, b"one", "b.test").unwrap_err();
        check(&verifier, b"two", "a.test").unwrap_err();
        // Which does not take back what was accepted before.
        accept(b"two", "b.test").await;
        check(&verifier, b"one", "a.test").unwrap();
        check(&verifier, b"one", "b.test").unwrap_err();
    }

    #[test]
    fn every_handshake_has_its_own_refusal() {
        let (_, verifier) = config().unwrap();
        let first = check(&verifier, b"one", "a.test").unwrap_err();
        let second = check(&verifier, b"two", "b.test").unwrap_err();
        for (error, certificate) in [(&second, b"two"), (&first, b"one")] {
            let digest: [u8; 32] = Sha256::digest(certificate).into();
            assert_eq!(Refusal::behind(error).unwrap().digest, digest);
        }
        let other = io::Error::new(io::ErrorKind::InvalidData, rustls::Error::DecryptError);
        assert!(Refusal::behind(&other).is_none());
    }

    #[test]
    fn key_share_selector_offers_one_pq_and_one_classical_share() {
        let selection = PreferPostQuantumKeyShares.select_key_shares(None, KX_GROUPS);
        let expected = KeyShareSelection::new().with(0).with(5);
        assert_eq!(selection, expected, "should offer X25519MLKEM768 (0) and X25519 (5)");
        assert_eq!(KX_GROUPS[0].name(), NamedGroup::X25519MLKEM768);
        assert_eq!(KX_GROUPS[5].name(), NamedGroup::X25519);
        assert_eq!(
            PreferPostQuantumKeyShares.select_key_shares(Some(2), KX_GROUPS),
            KeyShareSelection::new().with(2)
        );
    }

    #[test]
    fn prefers_post_quantum_groups_ciphers_and_signatures() {
        let (cfg, verifier) = config().unwrap();
        let provider = cfg.crypto_provider();
        let first_classical =
            provider.kx_groups.iter().position(|g| !is_post_quantum_group(g.name())).unwrap();
        assert!(first_classical >= 5, "all PQ groups must precede classical groups");
        assert!(
            provider.kx_groups[..first_classical].iter().all(|g| is_post_quantum_group(g.name()))
        );
        assert!(
            provider.kx_groups[first_classical..].iter().all(|g| !is_post_quantum_group(g.name()))
        );

        let schemes = verifier.supported_verify_schemes();
        assert_eq!(
            &schemes[..3],
            &[SignatureScheme::ML_DSA_87, SignatureScheme::ML_DSA_65, SignatureScheme::ML_DSA_44]
        );
    }

    fn der(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = content.len();
        if len < 0x80 {
            out.push(len as u8);
        } else if len < 0x100 {
            out.push(0x81);
            out.push(len as u8);
        } else {
            out.push(0x82);
            out.push((len >> 8) as u8);
            out.push(len as u8);
        }
        out.extend_from_slice(content);
        out
    }

    fn self_signed_ed25519_cert()
    -> (CertificateDer<'static>, rustls::pki_types::PrivateKeyDer<'static>) {
        use ::aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
        use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

        let pkcs8 =
            Ed25519KeyPair::generate_pkcs8(&::aws_lc_rs::rand::SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pub_key = pair.public_key().as_ref();

        let ed25519_alg = der(0x30, &[0x06, 0x03, 0x2B, 0x65, 0x70]);
        let cn_attr =
            der(0x30, &[&[0x06, 0x03, 0x55, 0x04, 0x03][..], &der(0x0C, b"localhost")].concat());
        let name = der(0x30, &der(0x31, &cn_attr));
        let validity =
            der(0x30, &[der(0x17, b"200101000000Z"), der(0x17, b"491231235959Z")].concat());
        let spki =
            der(0x30, &[&ed25519_alg[..], &der(0x03, &[&[0x00][..], pub_key].concat())].concat());
        let tbs = der(
            0x30,
            &[
                der(0xA0, &[0x02, 0x01, 0x02]),
                vec![0x02, 0x01, 0x01],
                ed25519_alg.clone(),
                name.clone(),
                validity,
                name,
                spki,
            ]
            .concat(),
        );
        let sig = pair.sign(&tbs);
        let cert_der = der(
            0x30,
            &[&tbs[..], &ed25519_alg[..], &der(0x03, &[&[0x00][..], sig.as_ref()].concat())]
                .concat(),
        );
        (
            CertificateDer::from(cert_der),
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec())),
        )
    }

    async fn handshake_with_server(
        server_groups: &[&'static dyn SupportedKxGroup],
        server_suites: &[SupportedCipherSuite],
        server_versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> (rustls::ProtocolVersion, Option<NamedGroup>, rustls::CipherSuite) {
        let (cert, key) = self_signed_ed25519_cert();
        let mut server_provider = aws_lc_rs::default_provider();
        server_provider.kx_groups = server_groups.to_vec();
        server_provider.cipher_suites = server_suites.to_vec();
        let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(server_provider))
            .with_protocol_versions(server_versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));

        let listener =
            tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = acceptor.accept(tcp).await;
        });

        let (client_cfg, verifier) = config().unwrap();
        let refusal = Refusal::behind(&check(&verifier, cert.as_ref(), "localhost").unwrap_err())
            .unwrap()
            .clone();
        verifier.ask(refusal, "localhost", &Trusting).await.unwrap();

        let tcp = TcpStream::connect(addr).await.unwrap();
        let stream = connect(Arc::new(client_cfg), "localhost", Socket::Tcp(tcp)).await.unwrap();
        let (_, conn) = stream.get_ref();
        let negotiated = (
            conn.protocol_version().unwrap(),
            conn.negotiated_key_exchange_group().map(|g| g.name()),
            conn.negotiated_cipher_suite().unwrap().suite(),
        );
        drop(stream);
        let _ = server.await;
        negotiated
    }

    #[tokio::test]
    async fn negotiates_post_quantum_tls_and_falls_back_to_classical() {
        use rustls::{
            CipherSuite, ProtocolVersion,
            crypto::aws_lc_rs::{cipher_suite as cs, kx_group as kx},
            version,
        };

        let all_suites = aws_lc_rs::ALL_CIPHER_SUITES;
        let default_versions = &[&version::TLS13, &version::TLS12];

        // Prefers X25519MLKEM768 and AES-256-GCM when server supports everything.
        let (ver, grp, suite) =
            handshake_with_server(aws_lc_rs::ALL_KX_GROUPS, all_suites, default_versions).await;
        assert_eq!(ver, ProtocolVersion::TLSv1_3);
        assert_eq!(grp, Some(NamedGroup::X25519MLKEM768));
        assert_eq!(suite, CipherSuite::TLS13_AES_256_GCM_SHA384);

        // Prefers NIST hybrid PQ and standalone ML-KEM over classical X25519, even when the server
        // lists X25519 ahead of the PQ group.
        for (pq_group, expected) in [
            (kx::SECP256R1MLKEM768, NamedGroup::secp256r1MLKEM768),
            (kx::SECP384R1MLKEM1024, NamedGroup::secp384r1MLKEM1024),
            (kx::MLKEM1024, NamedGroup::MLKEM1024),
            (kx::MLKEM768, NamedGroup::MLKEM768),
        ] {
            let (ver, grp, _) =
                handshake_with_server(&[kx::X25519, pq_group], all_suites, default_versions).await;
            assert_eq!(ver, ProtocolVersion::TLSv1_3);
            assert_eq!(grp, Some(expected), "should prefer {expected:?} over X25519");
        }

        // Falls back to classical ECDHE on hosts that do not support PQ.
        for (classical, expected) in
            [(kx::X25519, NamedGroup::X25519), (kx::SECP256R1, NamedGroup::secp256r1)]
        {
            let (ver, grp, _) =
                handshake_with_server(&[classical], all_suites, default_versions).await;
            assert_eq!(ver, ProtocolVersion::TLSv1_3);
            assert_eq!(grp, Some(expected));
        }

        // Prefers 256-bit ChaCha20-Poly1305 over 128-bit AES-GCM, falling back to AES-128.
        let (_, _, suite) = handshake_with_server(
            &[kx::X25519MLKEM768],
            &[cs::TLS13_AES_128_GCM_SHA256, cs::TLS13_CHACHA20_POLY1305_SHA256],
            default_versions,
        )
        .await;
        assert_eq!(suite, CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);

        let (_, _, suite) =
            handshake_with_server(&[kx::X25519], &[cs::TLS13_AES_128_GCM_SHA256], default_versions)
                .await;
        assert_eq!(suite, CipherSuite::TLS13_AES_128_GCM_SHA256);

        // Falls back to TLS 1.2 on legacy hosts that do not support TLS 1.3.
        let (ver, grp, suite) = handshake_with_server(
            &[kx::SECP256R1],
            &[cs::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256],
            &[&version::TLS12],
        )
        .await;
        assert_eq!(ver, ProtocolVersion::TLSv1_2);
        assert_eq!(grp, Some(NamedGroup::secp256r1));
        assert_eq!(suite, CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256);
    }

    #[tokio::test]
    async fn own_sessions_preserve_post_quantum_preference_across_connections() {
        use rustls::crypto::aws_lc_rs::kx_group as kx;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (cert, key) = self_signed_ed25519_cert();
        let mut server_provider = aws_lc_rs::default_provider();
        server_provider.kx_groups = vec![kx::X25519, kx::SECP256R1MLKEM768];
        let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(server_provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));

        let listener =
            tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut tls = acceptor.accept(tcp).await.unwrap();
                let _ = tls.write_all(b"ok").await;
                let _ = tls.shutdown().await;
            }
        });

        let (base_cfg, verifier) = config().unwrap();
        let refusal = Refusal::behind(&check(&verifier, cert.as_ref(), "localhost").unwrap_err())
            .unwrap()
            .clone();
        verifier.ask(refusal, "localhost", &Trusting).await.unwrap();
        let (ftps_cfg, sessions) = with_own_sessions(&base_cfg, Arc::default());
        assert!(!sessions.had_session());

        for _ in 0..2 {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let mut stream =
                connect(ftps_cfg.clone(), "localhost", Socket::Tcp(tcp)).await.unwrap();
            let mut buf = [0u8; 2];
            stream.read_exact(&mut buf).await.unwrap();
            assert_eq!(
                stream.get_ref().1.negotiated_key_exchange_group().map(|g| g.name()),
                Some(NamedGroup::secp256r1MLKEM768)
            );
        }
        assert!(sessions.had_session());
        assert_eq!(
            sessions.kx_hint(&ServerName::try_from("localhost").unwrap()),
            Some(NamedGroup::secp256r1MLKEM768)
        );
        let _ = server.await;
    }
}
