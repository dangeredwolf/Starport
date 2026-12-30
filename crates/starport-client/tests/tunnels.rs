//! Saved servers on the way to others, and tunnels, against SSH servers on this machine.
#![cfg(unix)]

#[path = "../../starport-core/tests/common/bastion.rs"]
mod bastion;
#[path = "../../starport-core/tests/common/mod.rs"]
mod common;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use bastion::Bastion;
use common::{Sshd, until};
use starport_client::{
    Address, Answer, Client, Jump, KnownServer, Presence, Prompter, SavedTunnel, SecretPurpose,
    SshSetup, TunnelCenter, TunnelObserver, TunnelPhase, TunnelReport,
};
use starport_core::{Forward, ForwardKind, Secret, SecretRequest, TrustDecision, TrustQuestion};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
};

/// Knows one password, and writes down who has asked for what.
struct Knows(&'static str, Mutex<Vec<String>>);

#[async_trait]
impl Prompter for Knows {
    async fn confirm_presence(&self) -> Presence {
        let mut log = self.1.lock().unwrap();
        log.push("presence".into());
        // Not at first.
        if log.len() > 1 { Presence::Confirmed } else { Presence::Declined }
    }
    async fn saved_secret(&self, _: &SecretPurpose) -> Option<Secret> {
        None
    }
    async fn save_secret(&self, _: &SecretPurpose, _: &Secret) {}
    async fn secret(&self, _: SecretRequest, jump_host: Option<String>) -> Option<Answer> {
        self.1.lock().unwrap().push(format!("password by {jump_host:?}"));
        Some(Answer { secret: self.0.to_owned().into(), remember: false })
    }
    async fn is_trusted(&self, _: &TrustQuestion) -> bool {
        false
    }
    async fn trust(&self, _: TrustQuestion, jump_host: Option<String>) -> TrustDecision {
        self.1.lock().unwrap().push(format!("trust by {jump_host:?}"));
        TrustDecision::Always
    }
    async fn connected(&self) {}
}

fn knows(password: &'static str) -> Arc<Knows> {
    Arc::new(Knows(password, Mutex::default()))
}

#[derive(Default)]
struct Counter(AtomicUsize);

impl TunnelObserver for Counter {
    fn tunnels_changed(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn known(id: &str, port: u16) -> KnownServer {
    let address = Address::parse(&format!("sftp://me@127.0.0.1:{port}")).unwrap();
    KnownServer { id: id.into(), title: "Bastion".into(), address, requires_presence: false }
}

fn setup(server: &Sshd) -> SshSetup {
    SshSetup { config_file: server.target(server.port, "").config_file, own: None }
}

#[tokio::test]
async fn a_saved_server_leads_to_another() {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let gate = Bastion::start("sesame", &[("127.0.0.1", 0)]).await;
    let known = [known("gate", gate.port)];
    let mut address = Address::parse("sftp://test").unwrap();
    address.jumps = vec![Jump::saved("GATE")];
    let prompter = knows("sesame");
    // The app has to say what the saved server is, or this would be a way around it.
    assert!(Client::new(&address, setup(&server), prompter.clone()).is_err());
    assert_eq!(address.route(&known).unwrap(), ["Bastion"]);
    let routed = address.routed(&known).unwrap();
    let client = Client::through(&address, &known, setup(&server), prompter.clone()).unwrap();
    assert!(client.leads_to(&routed, &[]));
    client.start_folder("").await.unwrap();
    let asked = prompter.1.lock().unwrap().clone();
    let by = "Some(\"Bastion\")";
    assert_eq!(asked, [format!("trust by {by}"), format!("password by {by}")]);
    assert!(!gate.bastion.opened.lock().unwrap().is_empty());
}

#[tokio::test]
async fn tunnels_through_guarded_servers_wait_for_the_user() {
    let server = Sshd::start("").await;
    let gate = Bastion::start("sesame", &[]).await;
    let known = [KnownServer { requires_presence: true, ..known("gate", gate.port) }];
    let folder = tempfile::tempdir().unwrap();
    let center = TunnelCenter::open(folder.path(), Arc::new(Counter::default()));
    let tunnel = SavedTunnel {
        id: "a".into(),
        through: vec![Jump::saved("gate")],
        forwards: vec![Forward::parse(ForwardKind::Dynamic, "", "").unwrap()],
        ..Default::default()
    };
    center.save(tunnel, &known).unwrap();
    let phase = || center.reports(&known).remove(0).phase;
    let prompter = knows("sesame");
    center.start("a", &known, setup(&server), prompter.clone());
    until(|| phase() == TunnelPhase::Failed).await;
    assert_eq!(*prompter.1.lock().unwrap(), ["presence"], "nothing was sent to the server");
    center.start("a", &known, setup(&server), prompter.clone());
    until(|| phase() == TunnelPhase::Connected).await;
    assert_eq!(prompter.1.lock().unwrap()[..2], ["presence", "presence"]);
    center.stop_all().await;
}

#[tokio::test]
async fn tunnels_are_kept_started_and_stopped() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            stream.try_write(b"hello").unwrap();
        }
    });
    let server = Sshd::start("").await;
    let gate = Bastion::start("sesame", &[("database.internal", service)]).await;
    let known = [known("gate", gate.port)];
    let folder = tempfile::tempdir().unwrap();
    let counter = Arc::new(Counter::default());
    let center = TunnelCenter::open(folder.path(), counter.clone());
    let mut tunnel = SavedTunnel {
        id: "a".into(),
        through: vec![Jump::saved("gate")],
        forwards: vec![Forward::parse(ForwardKind::Local, "", "database.internal:5432").unwrap()],
        ..Default::default()
    };
    assert!(!center.save(tunnel.clone(), &known).unwrap());
    let report = || -> TunnelReport { center.reports(&known).remove(0) };
    let is = |phase| move |report: TunnelReport| report.phase == phase;
    assert!(is(TunnelPhase::Stopped)(report()));
    assert_eq!(report().local_address, None);

    center.start("A", &known, setup(&server), knows("sesame"));
    until(|| is(TunnelPhase::Connected)(report())).await;
    let address = report().local_address.unwrap();
    let mut answer = [0; 5];
    let mut stream = TcpStream::connect(&address).await.unwrap();
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"hello");
    // What it is called makes no difference to the connection.
    tunnel.name = "Database".into();
    assert!(!center.save(tunnel.clone(), &known).unwrap());
    assert!(is(TunnelPhase::Connected)(report()));
    assert_eq!(report().title, "Database");
    // The same port again, right away.
    tunnel.forwards[0].listen_port = address.rsplit_once(':').unwrap().1.parse().unwrap();
    assert!(center.save(tunnel.clone(), &known).unwrap());
    center.start("a", &known, setup(&server), knows("sesame"));
    until(|| is(TunnelPhase::Connected)(report())).await;
    assert_eq!(report().local_address.unwrap(), address);
    // The server that it goes through is another one now, which the tunnel itself says nothing about.
    assert!(center.servers_changed(&known).is_empty());
    let moved = [KnownServer {
        address: Address::parse("sftp://me@192.0.2.1").unwrap(),
        ..known[0].clone()
    }];
    assert_eq!(center.servers_changed(&moved), ["a"]);
    until(|| is(TunnelPhase::Stopped)(report())).await;
    assert!(center.servers_changed(&moved).is_empty(), "it is not running anymore");
    center.start("a", &known, setup(&server), knows("sesame"));
    until(|| is(TunnelPhase::Connected)(report())).await;
    center.stop_all().await;
    until(|| is(TunnelPhase::Stopped)(report())).await;
    TcpStream::connect(&address).await.unwrap_err();

    center.start("a", &known, setup(&server), knows("wrong"));
    until(|| is(TunnelPhase::Failed)(report())).await;
    assert!(report().problem.is_some());
    let old = report().problem;
    center.start("a", &[], setup(&server), knows("sesame"));
    until(|| is(TunnelPhase::Failed)(report()) && report().problem != old).await;
    assert!(counter.0.load(Ordering::Relaxed) > 5);

    drop(center);
    let center = TunnelCenter::open(folder.path(), counter);
    assert_eq!(center.reports(&known)[0].tunnel, tunnel);
    center.remove("a").unwrap();
    assert!(center.reports(&known).is_empty());
}
