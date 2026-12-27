//! Ports that lead through a real OpenSSH server on this machine.
#![cfg(unix)]

mod common;

use std::{
    net::Ipv4Addr,
    sync::Arc,
    time::{Duration, Instant},
};

use common::*;
use starport_core::{
    ErrorKind, Forward, ForwardKind, TrustDecision, Tunnel, TunnelState, TunnelStatus,
    sftp::SshTarget,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// Sends back whatever it gets, after its name.
async fn echo(name: &'static str) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                stream.write_all(name.as_bytes()).await.unwrap();
                let (mut read, mut write) = stream.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    port
}

async fn says(port: u16, name: &str) -> bool {
    let Ok(stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await else { return false };
    answers(stream, name).await
}

async fn answers(mut stream: TcpStream, name: &str) -> bool {
    // Large enough to not fit into any window.
    let data = noise(5_000_000);
    let (mut read, mut write) = stream.split();
    let sending = async {
        if write.write_all(&data).await.is_ok() {
            let _ = write.shutdown().await;
        }
    };
    let mut answer = Vec::new();
    let receiving = read.read_to_end(&mut answer);
    let (_, received) = tokio::join!(sending, receiving);
    received.is_ok() && answer.starts_with(name.as_bytes()) && answer[name.len()..] == data
}

fn local(port: u16) -> Forward {
    Forward { host: "127.0.0.1".into(), port, ..Default::default() }
}

async fn until(tunnel: &Tunnel, reached: impl Fn(&TunnelState) -> bool) -> TunnelState {
    let mut state = tunnel.watch();
    let waiting = state.wait_for(|state| reached(state));
    let state = tokio::time::timeout(Duration::from_secs(20), waiting).await;
    state.unwrap_or_else(|_| panic!("still {:?}", tunnel.state())).unwrap().clone()
}

fn is_connected(state: &TunnelState) -> bool {
    matches!(state.status, TunnelStatus::Connected)
}

async fn connected(target: SshTarget, forwards: Vec<Forward>) -> Tunnel {
    let tunnel = Tunnel::start(target, forwards, Script::silent()).await.unwrap();
    until(&tunnel, is_connected).await;
    tunnel
}

async fn started() -> (Sshd, SshTarget) {
    start("").await
}

async fn start(options: &str) -> (Sshd, SshTarget) {
    let server = Sshd::start(options).await;
    server.introduce(server.port);
    let target = server.target(server.port, "");
    (server, target)
}

#[tokio::test]
async fn several_ports_share_a_connection() {
    let (server, target) = started().await;
    let (one, two) = tokio::join!(echo("one"), echo("two"));
    let tunnel = connected(target, vec![local(one), local(two)]).await;
    let ports = tunnel.state().ports;
    assert!(ports.iter().all(|port| *port != 0), "chosen for us");
    for n in 0..3 {
        let (a, b) = tokio::join!(says(ports[0], "one"), says(ports[1], "two"));
        assert!(a && b, "{n}");
    }
    assert_eq!(server.guests(), 1);

    tunnel.stop().await;
    assert!(matches!(tunnel.state().status, TunnelStatus::Stopped));
    // Free again, for example for the same tunnel.
    for port in ports {
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
    }
    let end = Instant::now() + Duration::from_secs(5);
    while server.guests() > 0 {
        assert!(Instant::now() < end, "still connected");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn stopping_ends_what_goes_through() {
    let (_server, target) = started().await;
    let tunnel = connected(target, vec![local(echo("hi").await)]).await;
    let port = tunnel.state().ports[0];
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
    let mut greeting = [0; 2];
    stream.read_exact(&mut greeting).await.unwrap();
    drop(tunnel);
    let end = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut greeting)).await;
    assert!(matches!(end.unwrap(), Ok(0) | Err(_)));
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.is_err());
}

#[tokio::test]
async fn a_taken_port_is_reported_right_away() {
    let (_server, target) = started().await;
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let forward = Forward { listen_port: port, ..local(1) };
    let error = Tunnel::start(target, vec![forward], Script::silent()).await.err().unwrap();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
    assert!(error.message.contains(&port.to_string()), "{error}");
}

#[tokio::test]
async fn others_are_not_let_in_by_accident() {
    let (_server, target) = started().await;
    let forward = Forward { listen_host: "0.0.0.0".into(), ..local(1) };
    let start = Tunnel::start(target, vec![forward], Script::silent()).await;
    assert_eq!(start.err().unwrap().kind, ErrorKind::InvalidInput);
}

#[tokio::test]
async fn comes_back_with_the_same_ports() {
    let server = Sshd::start("").await;
    let link = Proxy::start(server.port, Link::default()).await;
    server.introduce(link.port);
    let echo = echo("hi").await;
    let remote = Forward { kind: ForwardKind::Remote, ..local(echo) };
    let tunnel = connected(server.target(link.port, ""), vec![local(echo), remote]).await;
    let ports = tunnel.state().ports;
    assert!(says(ports[0], "hi").await && says(ports[1], "hi").await);

    link.cut();
    until(&tunnel, |state| !is_connected(state)).await;
    // Whoever comes now has to wait for a moment, but gets through.
    assert!(says(ports[0], "hi").await);
    until(&tunnel, is_connected).await;
    let state = tunnel.state();
    assert_eq!(state.ports[0], ports[0]);
    assert!(says(state.ports[1], "hi").await);

    // As after the computer was asleep. It has to be told, or else finds out within half a minute.
    link.freeze();
    tunnel.network_changed();
    let start = Instant::now();
    until(&tunnel, |state| !is_connected(state)).await;
    until(&tunnel, is_connected).await;
    assert!(start.elapsed() < Duration::from_secs(9), "{:?}", start.elapsed());
    assert!(says(ports[0], "hi").await);
}

#[tokio::test]
async fn a_port_on_the_server_leads_back_here() {
    let (_server, target) = started().await;
    let remote = Forward { kind: ForwardKind::Remote, ..local(echo("here").await) };
    let tunnel = connected(target, vec![remote]).await;
    let port = tunnel.state().ports[0];
    assert_ne!(port, 0);
    assert!(says(port, "here").await);
    tunnel.stop().await;
    let end = Instant::now() + Duration::from_secs(5);
    while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.is_ok() {
        assert!(Instant::now() < end, "still open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn ports_on_the_server_may_differ_by_address_only() {
    let (_server, target) = start("GatewayPorts clientspecified").await;
    // Not all systems have more than one of these.
    if TcpListener::bind("127.0.0.2:0").await.is_err() {
        return;
    }
    let listen_port = loop {
        let one = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = one.local_addr().unwrap().port();
        if TcpListener::bind(("127.0.0.2", port)).await.is_ok() {
            break port;
        }
    };
    let on = async |host: &str, name| {
        let to = local(echo(name).await);
        Forward { kind: ForwardKind::Remote, listen_host: host.into(), listen_port, ..to }
    };
    let forwards = vec![on("127.0.0.1", "one").await, on("127.0.0.2", "two").await];
    let _tunnel = connected(target, forwards).await;
    for (host, name) in [("127.0.0.1", "one"), ("127.0.0.2", "two")] {
        let stream = TcpStream::connect((host, listen_port)).await.unwrap();
        assert!(answers(stream, name).await, "{host}");
    }
}

#[tokio::test]
async fn a_server_may_refuse_to_open_ports() {
    let (_server, target) = start("AllowTcpForwarding local").await;
    let remote = Forward { kind: ForwardKind::Remote, ..local(1) };
    let tunnel = Tunnel::start(target, vec![remote], Script::silent()).await.unwrap();
    let state = until(&tunnel, |state| matches!(state.status, TunnelStatus::Failed(_))).await;
    let TunnelStatus::Failed(error) = state.status else { unreachable!() };
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
}

async fn through_proxy(port: u16, host: &str, to: u16) -> Result<TcpStream, u8> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
    stream.write_all(b"\x05\x01\x00").await.unwrap();
    let mut way = [0; 2];
    stream.read_exact(&mut way).await.unwrap();
    assert_eq!(way, [5, 0]);
    let mut request = vec![5, 1, 0, 3, host.len() as u8];
    request.extend(host.as_bytes());
    request.extend(to.to_be_bytes());
    stream.write_all(&request).await.unwrap();
    let mut answer = [0; 10];
    stream.read_exact(&mut answer).await.unwrap();
    if answer[1] == 0 { Ok(stream) } else { Err(answer[1]) }
}

#[tokio::test]
async fn a_proxy_leads_wherever_it_is_told() {
    let (_server, target) = started().await;
    let proxy = Forward { kind: ForwardKind::Dynamic, ..Default::default() };
    let tunnel = connected(target, vec![proxy]).await;
    let port = tunnel.state().ports[0];
    for name in ["one", "two"] {
        let stream = through_proxy(port, "localhost", echo(name).await).await.unwrap();
        assert!(answers(stream, name).await);
    }
    assert_eq!(through_proxy(port, "127.0.0.1", 1).await.unwrap_err(), 4);
    let problem = tunnel.state().problem.unwrap();
    assert!(problem.message.contains("127.0.0.1:1"), "{problem}");
}

#[tokio::test]
async fn says_so_if_the_server_forwards_nothing() {
    let (_server, target) = start("AllowTcpForwarding no").await;
    let tunnel = connected(target, vec![local(echo("hi").await)]).await;
    assert!(!says(tunnel.state().ports[0], "hi").await);
    let problem = until(&tunnel, |state| state.problem.is_some()).await.problem.unwrap();
    assert_eq!(problem.kind, ErrorKind::Unsupported);
}

#[tokio::test]
async fn goes_through_jump_hosts_and_asks_first() {
    let (bastion, _) = started().await;
    let server = Sshd::start("").await;
    let root = server.root();
    let config = format!(
        "Host bastion\nHostName 127.0.0.1\nPort {}\nIdentityFile {}/key\n\
         Host inner\nHostName 127.0.0.1\nPort {}\nIdentityFile {root}/key\nProxyJump bastion\n\
         Host *\nIdentityAgent none\nUserKnownHostsFile {root}/known_hosts\n\
         GlobalKnownHostsFile none\n",
        bastion.port,
        bastion.root().display(),
        server.port,
        root = root.display(),
    );
    let file = root.join("ssh_config");
    std::fs::write(&file, config).unwrap();
    let target = SshTarget { host: "inner".into(), config_file: Some(file), ..Default::default() };

    let wary: Arc<Script> = Script::silent();
    let forward = local(echo("hi").await);
    let tunnel = Tunnel::start(target.clone(), vec![forward.clone()], wary.clone()).await.unwrap();
    let state = until(&tunnel, |state| matches!(state.status, TunnelStatus::Failed(_))).await;
    let TunnelStatus::Failed(error) = state.status else { unreachable!() };
    assert_eq!(error.kind, ErrorKind::Untrusted);
    assert_eq!(wary.asked(), ["host"]);

    let script = Script::new(&[], Some(TrustDecision::Always));
    let tunnel = Tunnel::start(target, vec![forward], script.clone()).await.unwrap();
    until(&tunnel, is_connected).await;
    assert_eq!(script.asked(), ["host", "host"], "one for each");
    assert!(says(tunnel.state().ports[0], "hi").await);
    assert!(bastion.guests() > 0);
}
