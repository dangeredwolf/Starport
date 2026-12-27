#![allow(dead_code)]

use std::{
    collections::{HashMap, VecDeque},
    fs,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener as StdListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

use async_trait::async_trait;
use starport_core::{
    Interaction, JumpHost, Progress, RemotePath, Secret, SecretRequest, Session, TrustDecision,
    TrustQuestion,
    sftp::{SftpConnector, SshTarget},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{mpsc, watch},
    time::Instant,
};

/// Answers questions from a script and records what was asked. Unexpected questions are
/// cancelled, so a test that asserts "no questions" fails instead of hanging.
#[derive(Default)]
pub struct Script {
    pub secrets: Mutex<VecDeque<String>>,
    pub trust: Mutex<Option<TrustDecision>>,
    pub asked: Mutex<Vec<String>>,
    pub requests: Mutex<Vec<SecretRequest>>,
    /// Who answers for the servers on the way, by name. For others, this does it itself.
    pub jumps: Mutex<HashMap<String, Arc<Script>>>,
}

impl Script {
    pub fn silent() -> Arc<Self> {
        Arc::default()
    }

    pub fn new(secrets: &[&str], trust: Option<TrustDecision>) -> Arc<Self> {
        Arc::new(Self {
            secrets: Mutex::new(secrets.iter().map(ToString::to_string).collect()),
            trust: Mutex::new(trust),
            ..Default::default()
        })
    }

    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl Interaction for Script {
    async fn secret(&self, request: SecretRequest) -> Option<Secret> {
        let name = match &request {
            SecretRequest::Password { .. } => "password",
            SecretRequest::KeyPassphrase { .. } => "passphrase",
            SecretRequest::Challenge { .. } => "challenge",
            SecretRequest::Vault { .. } => "vault",
        };
        self.asked.lock().unwrap().push(name.into());
        self.requests.lock().unwrap().push(request);
        self.secrets.lock().unwrap().pop_front().map(Secret::new)
    }

    async fn trust(&self, question: TrustQuestion) -> TrustDecision {
        let name = match question {
            TrustQuestion::UnknownHost { .. } => "host",
            TrustQuestion::Certificate { .. } => "certificate",
            TrustQuestion::Command { .. } => "command",
        };
        self.asked.lock().unwrap().push(name.into());
        self.trust.lock().unwrap().unwrap_or(TrustDecision::Reject)
    }

    fn for_jump(&self, names: &[JumpHost]) -> Option<Arc<dyn Interaction>> {
        let jumps = self.jumps.lock().unwrap();
        let script = names.iter().find_map(|name| jumps.get(&name.host))?.clone();
        Some(script)
    }
}

pub fn run(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}: {}", String::from_utf8_lossy(&output.stderr));
}

pub fn make_key(path: &Path, passphrase: &str) {
    make_key_of_type("ed25519", path, passphrase);
}

pub fn make_key_of_type(kind: &str, path: &Path, passphrase: &str) {
    run(Command::new(Sshd::tool("ssh-keygen"))
        .args(["-q", "-t", kind, "-C", "test", "-N", passphrase, "-f"])
        .arg(path));
}

/// Whether the OpenSSH that tests run with has `ssh-mldsa44-ed25519`, as 10.6 and later do.
pub fn has_post_quantum_keys() -> bool {
    let output = Command::new(Sshd::tool("ssh")).args(["-Q", "key"]).output().unwrap();
    let has = String::from_utf8_lossy(&output.stdout).lines().any(|l| l == "ssh-mldsa44-ed25519");
    if !has {
        eprintln!("skipped: this needs OpenSSH 10.6, which STARPORT_OPENSSH can point to");
    }
    has
}

fn free_port() -> u16 {
    StdListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port()
}

/// A real OpenSSH server running as the current user, with one authorised key: `key`.
pub struct Sshd {
    pub dir: TempDir,
    pub port: u16,
    child: Child,
}

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Sshd {
    /// A program that comes with OpenSSH. STARPORT_OPENSSH can name the folder.
    pub fn tool(name: &str) -> PathBuf {
        if cfg!(windows) {
            let folder =
                std::env::var_os("STARPORT_OPENSSH").map(PathBuf::from).unwrap_or_else(|| {
                    Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32/OpenSSH")
                });
            folder.join(name).with_extension("exe")
        } else if let Some(folder) = std::env::var_os("STARPORT_OPENSSH") {
            Path::new(&folder).join(name)
        } else if name == "sshd" {
            "/usr/sbin/sshd".into() // sshd insists on an absolute path
        } else {
            name.into()
        }
    }

    pub async fn start(options: &str) -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("starport");
        let dir = if cfg!(windows) { builder.tempdir() } else { builder.tempdir_in("/tmp") };
        let dir = dir.unwrap();
        let root = plain(dir.path());
        let platform = if cfg!(windows) {
            format!("Subsystem sftp \"{}\"", slashed(&Self::tool("sftp-server")))
        } else {
            "UsePAM no\nSubsystem sftp internal-sftp".into()
        };
        fs::create_dir(root.join("files")).unwrap();
        make_key(&root.join("host"), "");
        make_key(&root.join("key"), "");
        fs::copy(root.join("key.pub"), root.join("authorized_keys")).unwrap();
        for _ in 0..5 {
            let port = free_port();
            let config = format!(
                "{options}\nListenAddress 127.0.0.1\nPort {port}\nHostKey \"{0}/host\"\nPidFile none\n\
                 AuthorizedKeysFile \"{0}/authorized_keys\"\nStrictModes no\n\
                 PerSourcePenalties no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n\
                 {platform}\n",
                slashed(&root)
            );
            fs::write(root.join("sshd_config"), config).unwrap();
            let log = fs::File::create(root.join("sshd.log")).unwrap();
            let mut child = Command::new(Self::tool("sshd"))
                .args(["-D", "-e", "-f"])
                .arg(root.join("sshd_config"))
                .stdin(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap();
            for _ in 0..200 {
                // Being able to connect proves nothing: another test may have taken the port since.
                if fs::read_to_string(root.join("sshd.log")).unwrap().contains("Server listening") {
                    return Self { dir, port, child };
                }
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        panic!("sshd did not start: {}", fs::read_to_string(root.join("sshd.log")).unwrap());
    }

    pub fn root(&self) -> PathBuf {
        plain(self.dir.path())
    }

    pub fn files(&self) -> PathBuf {
        self.root().join("files")
    }

    /// How many connections are open.
    pub fn guests(&self) -> usize {
        let output = Command::new("pgrep").args(["-P", &self.child.id().to_string()]).output();
        String::from_utf8(output.unwrap().stdout).unwrap().lines().count()
    }

    /// Records the server as known when reached through `port`.
    pub fn introduce(&self, port: u16) {
        let key = fs::read_to_string(self.root().join("host.pub")).unwrap();
        fs::write(self.root().join("known_hosts"), format!("[127.0.0.1]:{port} {key}")).unwrap();
    }

    /// A target whose SSH configuration is isolated from the machine's.
    pub fn target(&self, port: u16, options: &str) -> SshTarget {
        let root = self.root();
        let file = root.join("ssh_config");
        let config = format!(
            "Host test\n{options}\nHostName 127.0.0.1\nPort {port}\nIdentityAgent none\n\
             IdentityFile \"{0}/key\"\nUserKnownHostsFile \"{0}/known_hosts\"\n\
             GlobalKnownHostsFile none\n",
            slashed(&root)
        );
        fs::write(&file, config).unwrap();
        SshTarget { host: "test".into(), config_file: Some(file), ..Default::default() }
    }

    pub fn session(&self, port: u16, options: &str, script: &Arc<Script>) -> Session {
        Session::new(SftpConnector::new(self.target(port, options), script.clone()), 2)
    }
}

/// An SSH agent holding the given keys, in order.
pub struct SshAgent {
    child: Child,
    pub socket: PathBuf,
}

impl SshAgent {
    pub fn start(dir: &Path, keys: &[PathBuf]) -> Self {
        let socket = dir.join("agent");
        let child = Command::new(Sshd::tool("ssh-agent"))
            .arg("-D")
            .arg("-a")
            .arg(&socket)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        while !socket.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        for key in keys {
            run(Command::new(Sshd::tool("ssh-add"))
                .arg("-q")
                .arg(key)
                .env("SSH_AUTH_SOCK", &socket));
        }
        Self { child, socket }
    }
}

impl Drop for SshAgent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Sits between client and server and misbehaves on request.
pub struct Proxy {
    pub port: u16,
    state: Arc<ProxyState>,
}

#[derive(Clone, Copy, Default)]
pub struct Link {
    /// Added in each direction.
    pub delay: Duration,
    pub bytes_per_second: Option<u64>,
    /// Drop each connection once this many bytes have passed in either direction.
    pub cut_after: Option<u64>,
}

struct ProxyState {
    link: Link,
    delay: Box<dyn Fn() -> Duration + Send + Sync>,
    accepted: AtomicU64,
    /// Connections numbered below these are silent, or gone.
    frozen: watch::Sender<u64>,
    cut: watch::Sender<u64>,
}

impl Proxy {
    pub async fn start(server: u16, link: Link) -> Self {
        Self::start_with_delay(server, link, move || link.delay).await
    }

    /// Share a time-varying delay across all connections and both directions.
    pub async fn start_with_delay(
        server: u16,
        link: Link,
        delay: impl Fn() -> Duration + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        Self::serve_on(listener, server, link, delay)
    }

    /// On the IPv6 side of the same port. FTP servers name the ports that data goes through, so those
    /// cannot be changed on the way.
    pub async fn start_beside(server: u16, link: Link) -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, server)).await?;
        Ok(Self::serve_on(listener, server, link, move || link.delay))
    }

    fn serve_on(
        listener: TcpListener,
        server: u16,
        link: Link,
        delay: impl Fn() -> Duration + Send + Sync + 'static,
    ) -> Self {
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(ProxyState {
            link,
            delay: Box::new(delay),
            accepted: AtomicU64::new(0),
            frozen: watch::channel(0).0,
            cut: watch::channel(0).0,
        });
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let id = shared.accepted.fetch_add(1, SeqCst);
                tokio::spawn(shared.clone().serve(client, server, id));
            }
        });
        Self { port, state }
    }

    pub fn connections(&self) -> u64 {
        self.state.accepted.load(SeqCst)
    }

    /// Existing connections go silent without closing, as when a laptop sleeps or a router
    /// forgets them. New ones work.
    pub fn freeze(&self) {
        self.state.frozen.send_replace(self.connections());
    }

    pub fn cut(&self) {
        self.state.cut.send_replace(self.connections());
    }

    /// New ones work again after [`kill`](Self::kill).
    pub fn revive(&self) {
        self.state.cut.send_replace(self.connections());
    }

    /// Nothing gets through any more, now or later.
    pub fn kill(&self) {
        self.state.cut.send_replace(u64::MAX);
    }
}

impl ProxyState {
    async fn serve(self: Arc<Self>, client: TcpStream, server: u16, id: u64) {
        let socket = TcpSocket::new_v4().unwrap();
        // Linux sizes the server's send buffer by the number of packets in it. Those of the loopback
        // interface are so large that megabytes would wait there, ahead of everything else.
        #[cfg(target_os = "linux")]
        if self.link.bytes_per_second.is_some() {
            socket2::SockRef::from(&socket).set_tcp_mss(1460).unwrap();
            socket.set_recv_buffer_size(64 * 1024).unwrap();
        }
        let server = SocketAddr::from((Ipv4Addr::LOCALHOST, server));
        let Ok(server) = socket.connect(server).await else {
            return;
        };
        client.set_nodelay(true).unwrap();
        server.set_nodelay(true).unwrap();
        let (client_read, client_write) = client.into_split();
        let (server_read, server_write) = server.into_split();
        let mut cut = self.cut.subscribe();
        tokio::select! {
            () = self.pump(client_read, server_write, id) => {}
            () = self.pump(server_read, client_write, id) => {}
            _ = cut.wait_for(|cut| *cut > id) => {}
        }
    }

    async fn pump(
        &self,
        mut from: impl AsyncReadExt + Unpin + Send,
        mut to: impl AsyncWriteExt + Unpin,
        id: u64,
    ) {
        // Unbounded, so that delay does not also limit throughput.
        let (sender, mut receiver) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
        let limited = self.link.bytes_per_second.is_some();
        let read = async move {
            let mut buffer = vec![0; if limited { 4096 } else { 65536 }];
            while let Ok(n @ 1..) = from.read(&mut buffer).await {
                if sender.send((Instant::now() + (self.delay)(), buffer[..n].to_vec())).is_err() {
                    break;
                }
                // Real links push back on the sender instead of buffering without end.
                if let Some(rate) = self.link.bytes_per_second {
                    tokio::time::sleep(Duration::from_secs_f64(n as f64 / rate as f64)).await;
                }
            }
        };
        let write = async {
            let mut passed = 0;
            while let Some((due, data)) = receiver.recv().await {
                sleep_until(due).await;
                if *self.frozen.borrow() > id {
                    std::future::pending::<()>().await;
                }
                passed += data.len() as u64;
                if self.link.cut_after.is_some_and(|limit| passed > limit)
                    || to.write_all(&data).await.is_err()
                {
                    return;
                }
            }
        };
        // Data still in transit is delivered after the sender is done, but not the reverse.
        tokio::select! {
            () = write => {}
            () = async { read.await; std::future::pending().await } => {}
        }
    }
}

/// Tokio's timers are up to 16 ms late on Windows. Those of threads are not.
async fn sleep_until(due: Instant) {
    if cfg!(windows) {
        let left = due.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            tokio::task::spawn_blocking(move || std::thread::sleep(left)).await.unwrap();
        }
    } else {
        tokio::time::sleep_until(due).await;
    }
}

pub fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut data = Vec::with_capacity(len + 8);
    while data.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.extend_from_slice(&state.to_le_bytes());
    }
    data.truncate(len);
    data
}

pub fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Without symbolic links, nor the prefix that Windows adds and OpenSSH does not understand.
fn plain(path: &Path) -> PathBuf {
    let path = path.canonicalize().unwrap();
    match path.to_str().and_then(|path| path.strip_prefix(r"\\?\")) {
        Some(plain) => plain.into(),
        None => path,
    }
}

/// Only with slashes that OpenSSH takes on Windows, too.
pub fn slashed(path: &Path) -> String {
    let path = path.to_str().unwrap();
    if cfg!(windows) { path.replace('\\', "/") } else { path.into() }
}

/// What the server calls a file.
pub fn remote(path: &Path) -> RemotePath {
    if cfg!(windows) {
        return RemotePath::new(format!("/{}", slashed(path)).as_bytes());
    }
    RemotePath::new(path.as_os_str().as_encoded_bytes())
}

/// Everything below `root`, with the contents of files.
pub fn contents(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_str().unwrap().to_owned();
            if path.is_dir() {
                found.push((name, None));
                folders.push(path);
            } else {
                found.push((name, Some(fs::read(path).unwrap())));
            }
        }
    }
    found.sort();
    found
}

/// A file to upload, and what is in it. The folder it is in goes away with the first of these.
pub fn local(size: usize) -> (TempDir, PathBuf, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let (path, data) = (dir.path().join("source"), noise(size));
    fs::write(&path, &data).unwrap();
    (dir, path, data)
}

/// Waits for up to ten seconds.
pub async fn until(is_true: impl Fn() -> bool) {
    for _ in 0..400 {
        if is_true() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("that never happened");
}

/// Gets in the way of a transfer: cuts the connection, and the last time lets it go silent instead.
pub struct Interruptions<'a> {
    proxy: &'a Proxy,
    session: &'a Session,
    ends_silently: bool,
    state: Mutex<InterruptionState>,
}

#[derive(Default)]
struct InterruptionState {
    /// How far the transfer has to be, the next one last.
    due: Vec<u64>,
    last: u64,
    restarts: Vec<u64>,
}

impl<'a> Interruptions<'a> {
    pub fn new(proxy: &'a Proxy, session: &'a Session) -> Self {
        Self { proxy, session, ends_silently: true, state: Mutex::default() }
    }

    /// For servers that lock a file for as long as they believe that somebody is sending it.
    pub fn only_cuts(self) -> Self {
        Self { ends_silently: false, ..self }
    }

    /// Before each transfer: how far it gets until the first and the second one.
    pub fn plan(&self, first: u64, second: u64) {
        let due = vec![second, first];
        *self.state.lock().unwrap() = InterruptionState { due, ..Default::default() };
    }

    pub fn note(&self, progress: Progress) {
        let mut state = self.state.lock().unwrap();
        let before = std::mem::replace(&mut state.last, progress.transferred);
        if progress.transferred < before {
            state.restarts.push(progress.transferred);
        }
        if state.due.last().is_some_and(|at| progress.transferred > *at) {
            state.due.pop();
            if state.due.is_empty() && self.ends_silently {
                self.proxy.freeze();
                self.session.network_changed();
            } else {
                self.proxy.cut();
            }
        }
    }

    pub fn are_over(&self) -> bool {
        self.state.lock().unwrap().due.is_empty()
    }

    /// Where the transfer continued, if that was before where it had been.
    pub fn restarts(&self) -> Vec<u64> {
        self.state.lock().unwrap().restarts.clone()
    }
}
