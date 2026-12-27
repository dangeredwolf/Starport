//! Which certificates the user is asked about, and when. The servers are made up; see servers.rs
//! for real ones.

mod common;
#[path = "common/http.rs"]
mod http;

use std::{
    net::Ipv4Addr,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};

use async_trait::async_trait;
use common::run;
use http::{Answer, Request, answer, receive, respond};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use starport_core::{
    ErrorKind, Interaction, Secret, SecretRequest, Session, TrustDecision, TrustQuestion,
    ftp::{FtpConnector, FtpTarget, Security},
    s3::{S3Connector, S3Target},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::TlsAcceptor;

/// Has a certificate that nobody trusts, and is a different one each time.
fn acceptor() -> TlsAcceptor {
    let dir = tempfile::tempdir().unwrap();
    let (key, certificate) = (dir.path().join("key"), dir.path().join("certificate"));
    run(Command::new("openssl")
        .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1"])
        .args(["-nodes", "-days", "2", "-subj", "/CN=localhost", "-keyout"])
        .arg(&key)
        .arg("-out")
        .arg(&certificate));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_file(certificate).unwrap()],
            PrivateKeyDer::from_pem_file(key).unwrap(),
        )
        .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

/// Knows the password, and trusts all hosts but one.
#[derive(Default)]
struct User {
    rejects: Option<&'static str>,
    /// The hosts whose certificates there were questions about.
    asked: Mutex<Vec<String>>,
}

impl User {
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl Interaction for User {
    async fn secret(&self, _: SecretRequest) -> Option<Secret> {
        Some(Secret::new("wonderland".into()))
    }

    async fn trust(&self, question: TrustQuestion) -> TrustDecision {
        let TrustQuestion::Certificate { host, .. } = question else { unreachable!() };
        self.asked.lock().unwrap().push(host.clone());
        match self.rejects == Some(&*host) {
            true => TrustDecision::Reject,
            false => TrustDecision::Once,
        }
    }
}

/// Has one bucket, which goes by a host name of its own.
fn storage(request: &Request) -> Answer {
    let list = match request.header("host").starts_with("files.") {
        true => {
            "<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>a</Key>\
             <Size>1</Size></Contents></ListBucketResult>"
        }
        false if request.path.starts_with("/files") => {
            return answer(403, "<Error><Code>PathStyleDomainForbidden</Code></Error>");
        }
        false => {
            "<ListAllMyBucketsResult><Buckets><Bucket><Name>files</Name></Bucket></Buckets>\
             </ListAllMyBucketsResult>"
        }
    };
    answer(200, list)
}

async fn s3(user: &Arc<User>) -> Session {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let tls = acceptor();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tls = tls.clone();
            tokio::spawn(async move {
                let Ok(stream) = tls.accept(stream).await else { return };
                let mut stream = BufReader::new(stream);
                while let Some(request) = receive(&mut stream).await {
                    respond(&mut stream, &request, &storage(&request)).await;
                }
            });
        }
    });
    let target = S3Target {
        host: "localhost".into(),
        port: Some(port),
        access_key: Some("alice".into()),
        region: None,
        encrypted: true,
    };
    Session::new(S3Connector::new(target, user.clone()).unwrap(), 4)
}

#[tokio::test]
async fn buckets_with_their_own_host_are_asked_about() {
    let user = Arc::new(User::default());
    let session = s3(&user).await;
    session.connect().await.unwrap();
    assert_eq!(user.asked(), ["localhost"]);
    assert_eq!(session.list(&"/files".into()).await.unwrap()[0].name, b"a");
    assert_eq!(user.asked(), ["localhost", "files.localhost"]);
    // Once each.
    session.disconnect().await;
    session.list(&"/".into()).await.unwrap();
    session.list(&"/files".into()).await.unwrap();
    assert_eq!(user.asked().len(), 2);
}

#[tokio::test]
async fn rejected_buckets_leave_the_others_alone() {
    let user = Arc::new(User { rejects: Some("files.localhost"), ..Default::default() });
    let session = s3(&user).await;
    let error = session.list(&"/files".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Untrusted, "{error}");
    assert_eq!(session.list(&"/".into()).await.unwrap()[0].name, b"files");
    assert_eq!(user.asked(), ["localhost", "files.localhost"]);
}

struct Ftps {
    control: TlsAcceptor,
    data: TlsAcceptor,
    /// From then on it does not know encryption any more.
    has_refused_data: AtomicBool,
}

impl Ftps {
    async fn serve(self: Arc<Self>, mut stream: TcpStream) -> Option<()> {
        stream.write_all(b"220 Hello\r\n").await.ok()?;
        let mut line = String::new();
        BufReader::new(&mut stream).read_line(&mut line).await.ok()?;
        if self.has_refused_data.load(SeqCst) {
            return stream.write_all(b"502 No\r\n").await.ok();
        }
        assert_eq!(line, "AUTH TLS\r\n");
        stream.write_all(b"234 Go on\r\n").await.ok()?;
        let stream = self.control.accept(stream).await.ok()?;
        self.talk(BufReader::new(stream)).await
    }

    async fn talk(&self, mut stream: BufReader<impl AsyncRead + AsyncWrite + Unpin>) -> Option<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await.ok().filter(|length| *length > 0)?;
            let reply = match line.split_whitespace().next()? {
                "USER" => "331 Password?".to_owned(),
                "PASS" => "230 Welcome".to_owned(),
                "FEAT" => "502 No".to_owned(),
                "CWD" => "250 Done".to_owned(),
                "PASV" => format!("227 Here (127,0,0,1,{},{})", port / 256, port % 256),
                "LIST" => "150 Coming".to_owned(),
                _ => "200 Fine".to_owned(),
            };
            stream.write_all(format!("{reply}\r\n").as_bytes()).await.ok()?;
            if line.starts_with("LIST") {
                let (data, _) = listener.accept().await.ok()?;
                // TLS 1.3 servers are done before they hear that they were refused.
                if let Ok(data) = self.data.accept(data).await {
                    let _ = BufReader::new(data).read_line(&mut String::new()).await;
                }
                self.has_refused_data.store(true, SeqCst);
            }
        }
    }
}

/// The control connection is fine, the data connection is not. That says nothing about why the next
/// control connection fails.
#[tokio::test]
async fn refused_data_connections_are_not_blamed_later() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = Arc::new(Ftps {
        control: acceptor(),
        data: acceptor(),
        has_refused_data: AtomicBool::new(false),
    });
    let shared = server.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(shared.clone().serve(stream));
        }
    });
    let user = Arc::new(User::default());
    let target = FtpTarget {
        host: "localhost".into(),
        port: Some(port),
        user: Some("alice".into()),
        security: Security::Explicit,
    };
    let session = Session::new(FtpConnector::new(target, user.clone()).unwrap(), 4);
    session.connect().await.unwrap();
    session.list(&"/".into()).await.unwrap_err();
    assert!(server.has_refused_data.load(SeqCst));
    session.disconnect().await;
    let error = session.list(&"/".into()).await.unwrap_err();
    assert!(error.message.contains("doesn't support encryption"), "{error}");
    assert_eq!(user.asked(), ["localhost"]);
}

#[tokio::test]
async fn implicit_tls_suggests_explicit_to_servers_that_greet_in_the_clear() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                stream.write_all(b"220 Hello\r\n").await.unwrap();
                // Stays until the client leaves.
                let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
            });
        }
    });
    let user = Arc::new(User::default());
    let target = FtpTarget {
        host: "localhost".into(),
        port: Some(port),
        user: Some("alice".into()),
        security: Security::Implicit,
    };
    let session = Session::new(FtpConnector::new(target, user.clone()).unwrap(), 4);
    let error = session.connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
    assert!(error.message.contains("Try explicit TLS"), "{error}");
    assert!(user.asked().is_empty());
}
