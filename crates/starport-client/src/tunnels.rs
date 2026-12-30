//! Tunnels that the user has set up, and those that are running. They have nothing to do with any files.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use starport_core::{
    Error, ErrorKind, Forward, ForwardKind, Interaction, Result, Tunnel, TunnelState, TunnelStatus,
};
use starport_text::text;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{
    Address, Jump, KnownServer, Prompter, Scheme, SshSetup,
    auth::Authenticator,
    caught_now, detach, enter, lock,
    server::{hops, route},
    store,
};

/// Never contains secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SavedTunnel {
    pub id: String,
    /// May be empty, see [`title`](Self::title).
    pub name: String,
    /// The SSH server that the tunnel ends at, after those on the way there.
    pub through: Vec<Jump>,
    #[serde(with = "saved_forwards")]
    pub forwards: Vec<Forward>,
    /// Connect it when the app starts.
    pub starts_with_app: bool,
}

/// The core has no opinion on files.
mod saved_forwards {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum Kind {
        Local,
        Remote,
        Dynamic,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Saved {
        kind: Kind,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        listen_host: String,
        /// None for any that is free.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        listen_port: Option<u16>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_exposed: bool,
    }

    pub fn serialize<S: Serializer>(forwards: &[Forward], to: S) -> Result<S::Ok, S::Error> {
        to.collect_seq(forwards.iter().cloned().map(|forward| Saved {
            kind: match forward.kind {
                ForwardKind::Local => Kind::Local,
                ForwardKind::Remote => Kind::Remote,
                ForwardKind::Dynamic => Kind::Dynamic,
            },
            listen_host: forward.listen_host,
            listen_port: Some(forward.listen_port).filter(|port| *port != 0),
            host: forward.host,
            port: Some(forward.port).filter(|port| *port != 0),
            is_exposed: forward.is_exposed,
        }))
    }

    pub fn deserialize<'a, D: Deserializer<'a>>(from: D) -> Result<Vec<Forward>, D::Error> {
        let saved = Vec::<Saved>::deserialize(from)?.into_iter();
        Ok(saved
            .map(|saved| Forward {
                kind: match saved.kind {
                    Kind::Local => ForwardKind::Local,
                    Kind::Remote => ForwardKind::Remote,
                    Kind::Dynamic => ForwardKind::Dynamic,
                },
                listen_host: saved.listen_host,
                listen_port: saved.listen_port.unwrap_or(0),
                host: saved.host,
                port: saved.port.unwrap_or(0),
                is_exposed: saved.is_exposed,
            })
            .collect())
    }

    type Result<T, E> = std::result::Result<T, E>;
}

impl SavedTunnel {
    /// What it is called, or else where it leads.
    pub fn title(&self) -> String {
        match (self.name.trim(), self.forwards.first()) {
            ("", Some(forward)) if forward.kind != ForwardKind::Dynamic => {
                forward.destination_text()
            }
            ("", _) => text!("SOCKS Proxy"),
            (name, _) => name.into(),
        }
    }

    /// The SSH server, as if there were files on it, with the way there.
    fn address(&self, known: &[KnownServer]) -> Result<Address> {
        let mut address = Address {
            scheme: Scheme::Sftp,
            host: String::new(),
            port: None,
            user: String::new(),
            region: None,
            folder: String::new(),
            ssh_key: None,
            jumps: self.through.clone(),
        };
        address = address.routed(known)?;
        let missing =
            || Error::new(ErrorKind::InvalidInput, text!("Choose an SSH server for the tunnel."));
        let Jump { host, port, user, ssh_key, .. } = address.jumps.pop().ok_or_else(missing)?;
        address = Address { host, port, user, ssh_key, ..address };
        if !address.is_complete() {
            return Err(missing());
        }
        Ok(address)
    }

    /// Whether it could be started, as far as one can tell without trying.
    pub fn validate(&self, known: &[KnownServer]) -> Result<()> {
        self.address(known)?;
        if self.forwards.is_empty() {
            return Err(Error::new(ErrorKind::InvalidInput, text!("the tunnel leads nowhere")));
        }
        self.forwards.iter().try_for_each(Forward::validate)
    }

    /// Whether other computers could connect, and nobody has agreed to that yet.
    pub fn is_open_to_others(&self) -> bool {
        self.forwards.iter().any(|forward| forward.is_open_to_others() && !forward.is_exposed)
    }

    /// What the user has agreed to for `previous` does not have to be asked again.
    pub fn keep_consent(&mut self, previous: &Self) {
        for forward in &mut self.forwards {
            let agreed = Forward { is_exposed: true, ..forward.clone() };
            forward.is_exposed |=
                forward.is_open_to_others() && previous.forwards.contains(&agreed);
        }
    }

    /// The user has agreed to let other computers connect.
    pub fn expose(&mut self) {
        for forward in &mut self.forwards {
            forward.is_exposed = forward.is_open_to_others();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelPhase {
    Stopped,
    Connecting,
    Connected,
    /// It was interrupted, and tries again by itself.
    Waiting,
    /// It takes the user to go on from here.
    Failed,
}

/// A tunnel, along with how it is doing.
#[derive(Debug, Clone)]
pub struct TunnelReport {
    pub tunnel: SavedTunnel,
    pub title: String,
    pub phase: TunnelPhase,
    /// How it is doing, in one line.
    pub status: String,
    /// What went wrong. There may be something even while it is connected.
    pub problem: Option<String>,
    /// From where to where, with a line for each of the forwards.
    pub summary: String,
    /// What the user calls the SSH server that it ends at.
    pub server: Option<String>,
    /// What to enter in other programs on this computer, such as `127.0.0.1:5433`.
    pub local_address: Option<String>,
}

impl TunnelReport {
    pub fn is_active(&self) -> bool {
        !matches!(self.phase, TunnelPhase::Stopped | TunnelPhase::Failed)
    }

    fn new(tunnel: SavedTunnel, state: Option<&TunnelState>, known: &[KnownServer]) -> Self {
        // Once it has ended, automatic ports are anybody's, and the next ones are different.
        let has_ended = |state: &&TunnelState| {
            matches!(state.status, TunnelStatus::Stopped | TunnelStatus::Failed(_))
        };
        let ports: Vec<_> = match state.filter(|state| !has_ended(state)) {
            Some(state) => state.ports.clone(),
            None => tunnel.forwards.iter().map(|forward| forward.listen_port).collect(),
        };
        let server = route(&tunnel.through, known).ok().and_then(|mut titles| titles.pop());
        let remote = || server.clone().unwrap_or_else(|| text!("SSH server"));
        let endpoint = |forward: &Forward, port: u16| {
            let host = match forward.listen_host.as_str() {
                "" => "127.0.0.1",
                "*" => "0.0.0.0",
                host => host,
            };
            (port != 0).then(|| starport_core::join_port(host, port))
        };
        let lines = tunnel.forwards.iter().zip(&ports).map(|(forward, port)| {
            let from = match (forward.kind, *port) {
                (ForwardKind::Remote, 0) => text!("{server}, automatic port", server = remote()),
                (ForwardKind::Remote, port) => {
                    text!("{server}, port {port}", server = remote())
                }
                (_, port) => endpoint(forward, port).unwrap_or_else(|| text!("Automatic port")),
            };
            match forward.kind {
                ForwardKind::Dynamic if *port == 0 => text!("SOCKS proxy on an automatic port"),
                ForwardKind::Dynamic => text!("SOCKS proxy on {address}", address = from),
                _ => format!("{from} → {}", forward.destination_text()),
            }
        });
        let summary = lines.collect::<Vec<_>>().join("\n");
        // Other programs cannot connect to all addresses at once.
        let own = tunnel.forwards.iter().zip(&ports);
        let mut own = own.filter(|(forward, _)| forward.kind != ForwardKind::Remote);
        let local_address = own.next().and_then(|(forward, port)| {
            let is_any = matches!(forward.listen_host.as_str(), "*" | "0.0.0.0" | "::");
            match is_any {
                true => endpoint(&Forward::default(), *port),
                false => endpoint(forward, *port),
            }
        });
        let (phase, status, problem) = match state.map(|state| &state.status) {
            None | Some(TunnelStatus::Stopped) => {
                (TunnelPhase::Stopped, text!("Not connected"), None)
            }
            Some(TunnelStatus::Connecting) => (TunnelPhase::Connecting, text!("Connecting…"), None),
            Some(TunnelStatus::Connected) => {
                let problem = state.and_then(|state| state.problem.as_ref());
                (TunnelPhase::Connected, text!("Connected"), problem)
            }
            Some(TunnelStatus::Waiting(error)) => {
                (TunnelPhase::Waiting, text!("Trying to reconnect…"), Some(error))
            }
            Some(TunnelStatus::Failed(error)) => {
                (TunnelPhase::Failed, text!("Could not connect"), Some(error))
            }
        };
        let problem = problem
            .filter(|error| error.kind != ErrorKind::Cancelled)
            .map(|error| error.message.clone());
        let title = tunnel.title();
        Self { tunnel, title, phase, status, problem, summary, server, local_address }
    }
}

/// Told that some [report](TunnelCenter::reports) is a different one now. Called from any thread, and should not
/// take long.
pub trait TunnelObserver: Send + Sync + 'static {
    fn tunnels_changed(&self);
}

struct Running {
    id: String,
    /// Where it leads, with the way there as it was when it started. `None` if there was none.
    address: Option<Address>,
    forwards: Vec<Forward>,
    state: TunnelState,
    stop: CancellationToken,
    /// Its ports are free again.
    done: watch::Receiver<bool>,
    /// Tells it from others with the same identity.
    number: u64,
    network: watch::Sender<()>,
}

impl Running {
    fn is_active(&self) -> bool {
        !is_over(&self.state) && !self.stop.is_cancelled()
    }

    /// Whether it still does what `tunnel` says, now that these servers are known.
    fn follows(&self, tunnel: &SavedTunnel, known: &[KnownServer]) -> bool {
        self.address == tunnel.address(known).ok() && self.forwards == tunnel.forwards
    }
}

fn is_over(state: &TunnelState) -> bool {
    matches!(state.status, TunnelStatus::Failed(_) | TunnelStatus::Stopped)
}

#[derive(Default)]
struct Tunnels {
    saved: Vec<SavedTunnel>,
    running: Vec<Running>,
    count: u64,
}

/// All tunnels of an app, and the file that they are in. Dropping this stops them.
pub struct TunnelCenter {
    folder: PathBuf,
    shared: Arc<Shared>,
}

struct Shared {
    tunnels: Mutex<Tunnels>,
    observer: Arc<dyn TunnelObserver>,
}

const NAME: &str = "Tunnels";

impl Drop for TunnelCenter {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

impl Shared {
    fn changed(&self) {
        let _ = caught_now(|| self.observer.tunnels_changed());
    }

    fn set(&self, number: u64, state: TunnelState) {
        let mut tunnels = lock(&self.tunnels);
        if let Some(running) = tunnels.running.iter_mut().find(|r| r.number == number) {
            running.state = state;
            drop(tunnels);
            self.changed();
        }
    }

    /// Nothing is left of it but the reason, if it has failed.
    fn ended(&self, number: u64, state: TunnelState) {
        let mut tunnels = lock(&self.tunnels);
        let Tunnels { saved, running, .. } = &mut *tunnels;
        let has_failed = matches!(state.status, TunnelStatus::Failed(_));
        let mut changed = false;
        if let Some(index) = running.iter().position(|r| r.number == number) {
            let is_listed = saved.iter().any(|tunnel| is(&tunnel.id, &running[index].id));
            if has_failed && is_listed {
                running[index].state = state;
            } else {
                running.remove(index);
            }
            changed = true;
        }
        drop(tunnels);
        if changed {
            self.changed();
        }
    }
}

fn is(id: &str, other: &str) -> bool {
    // Not all systems write these the same way.
    id.eq_ignore_ascii_case(other)
}

impl TunnelCenter {
    /// `folder` is where the app keeps its own files.
    pub fn open(folder: &Path, observer: Arc<dyn TunnelObserver>) -> Self {
        let tunnels = Tunnels { saved: store::load(folder, NAME), ..Default::default() };
        let shared = Arc::new(Shared { tunnels: Mutex::new(tunnels), observer });
        Self { folder: folder.into(), shared }
    }

    /// In the order in which they were added.
    pub fn reports(&self, known: &[KnownServer]) -> Vec<TunnelReport> {
        let tunnels = lock(&self.shared.tunnels);
        let report = |tunnel: &SavedTunnel| {
            let running = tunnels.running.iter().find(|running| is(&running.id, &tunnel.id));
            TunnelReport::new(tunnel.clone(), running.map(|running| &running.state), known)
        };
        tunnels.saved.iter().map(report).collect()
    }

    /// Adds the tunnel, or updates the one with the same identity. If that one leads somewhere else now, it is
    /// stopped. Returns whether that has happened, as it is probably to be started again.
    pub fn save(&self, tunnel: SavedTunnel, known: &[KnownServer]) -> Result<bool> {
        let id = tunnel.id.clone();
        let mut tunnels = lock(&self.shared.tunnels);
        let mut saved = tunnels.saved.clone();
        match saved.iter_mut().find(|other| is(&other.id, &id)) {
            Some(existing) => *existing = tunnel,
            None => saved.push(tunnel),
        }
        self.write(&mut tunnels, saved)?;
        drop(tunnels);
        let stopped = self.stop_if_elsewhere(known, Some(&id));
        self.shared.changed();
        Ok(!stopped.is_empty())
    }

    /// Call when these servers are not what they were. Stops those tunnels that lead somewhere else now, and
    /// returns their identities, as they are probably to be started again.
    pub fn servers_changed(&self, known: &[KnownServer]) -> Vec<String> {
        self.stop_if_elsewhere(known, None)
    }

    /// With an identity, only that one.
    fn stop_if_elsewhere(&self, known: &[KnownServer], id: Option<&str>) -> Vec<String> {
        let tunnels = lock(&self.shared.tunnels);
        let Tunnels { saved, running, .. } = &*tunnels;
        let leads_elsewhere = |running: &&Running| {
            let tunnel = saved.iter().find(|tunnel| is(&tunnel.id, &running.id));
            let is_meant = id.is_none_or(|id| is(&running.id, id));
            is_meant
                && running.is_active()
                && tunnel.is_some_and(|tunnel| !running.follows(tunnel, known))
        };
        let stopped = running.iter().filter(leads_elsewhere);
        let stopped = stopped.map(|running| {
            running.stop.cancel();
            running.id.clone()
        });
        stopped.collect()
    }

    /// Also stops it.
    pub fn remove(&self, id: &str) -> Result<()> {
        let mut tunnels = lock(&self.shared.tunnels);
        let saved = tunnels.saved.iter().filter(|other| !is(&other.id, id)).cloned().collect();
        self.write(&mut tunnels, saved)?;
        // The others go away by themselves once they are done.
        tunnels.running.retain(|running| {
            if !is(&running.id, id) {
                return true;
            }
            running.stop.cancel();
            !is_over(&running.state)
        });
        drop(tunnels);
        self.shared.changed();
        Ok(())
    }

    fn write(&self, tunnels: &mut Tunnels, saved: Vec<SavedTunnel>) -> Result<()> {
        store::save(&self.folder, NAME, &saved).map_err(|error| {
            Error::new(ErrorKind::LocalIo, text!("cannot save the tunnels: {error}"))
        })?;
        tunnels.saved = saved;
        Ok(())
    }

    /// What goes wrong from here on is to be found in the report. If it is running already, nothing happens.
    pub fn start(
        &self,
        id: &str,
        known: &[KnownServer],
        ssh: SshSetup,
        prompter: Arc<dyn Prompter>,
    ) {
        let mut tunnels = lock(&self.shared.tunnels);
        let Some(tunnel) = tunnels.saved.iter().find(|tunnel| is(&tunnel.id, id)).cloned() else {
            return;
        };
        let previous = tunnels.running.iter().position(|running| is(&running.id, id));
        if previous.is_some_and(|index| tunnels.running[index].is_active()) {
            return;
        }
        let address = tunnel.address(known);
        let own_address = address.as_ref().ok().cloned();
        let target = address.and_then(|address| {
            tunnel.validate(known)?;
            let mut hops = hops(&tunnel.through, known)?;
            // That is where it ends.
            hops.pop();
            // With where it ends among those on the way, as that is a saved server as well.
            let way = Address { jumps: tunnel.through.clone(), ..address.clone() };
            let needs_presence = way.needs_presence(known);
            let auth = Authenticator::guarding(Scheme::Sftp, hops, prompter, needs_presence);
            Ok((address.ssh_target(ssh)?, auth))
        });
        let previous = previous.map(|index| tunnels.running.remove(index));
        let ports = tunnel.forwards.iter().map(|forward| forward.listen_port).collect();
        let state = TunnelState { status: TunnelStatus::Connecting, ports, problem: None };
        tunnels.count += 1;
        let number = tunnels.count;
        let stop = CancellationToken::new();
        let (finished, done) = watch::channel(false);
        let (network, mut network_changes) = watch::channel(());
        let id = tunnel.id.clone();
        let (own_state, own_stop) = (state.clone(), stop.clone());
        let (address, forwards) = (own_address, tunnel.forwards.clone());
        let running = Running { id, address, forwards, state, stop, done, number, network };
        tunnels.running.push(running);
        drop(tunnels);

        let (shared, stop, state) = (self.shared.clone(), own_stop, own_state);
        detach(async move {
            // It may still have the ports.
            if let Some(mut previous) = previous {
                previous.stop.cancel();
                let _ = previous.done.wait_for(|done| *done).await;
            }
            let (target, auth) = match target {
                Ok(target) => target,
                Err(error) => {
                    finished.send_replace(true);
                    let status = TunnelStatus::Failed(error);
                    return shared.ended(number, TunnelState { status, ..state });
                }
            };
            let starting = async {
                auth.admit().await?;
                Tunnel::start(target, tunnel.forwards, auth.clone()).await
            };
            let end = match stop.run_until_cancelled(starting).await {
                None => TunnelState { status: TunnelStatus::Stopped, ..state },
                Some(Err(error)) => TunnelState { status: TunnelStatus::Failed(error), ..state },
                Some(Ok(tunnel)) => {
                    let mut watch = tunnel.watch();
                    loop {
                        let state = watch.borrow_and_update().clone();
                        if is_over(&state) {
                            break;
                        }
                        shared.set(number, state);
                        tokio::select! {
                            _ = watch.changed() => {}
                            Ok(()) = network_changes.changed() => tunnel.network_changed(),
                            () = stop.cancelled() => break,
                        }
                    }
                    tunnel.stop().await;
                    tunnel.state()
                }
            };
            auth.close();
            finished.send_replace(true);
            shared.ended(number, end);
        });
        self.shared.changed();
    }

    /// Returns whether it was running.
    pub fn stop(&self, id: &str) -> bool {
        let tunnels = lock(&self.shared.tunnels);
        let Some(running) = tunnels.running.iter().find(|running| is(&running.id, id)) else {
            return false;
        };
        let was_active = running.is_active();
        running.stop.cancel();
        was_active
    }

    /// The computer woke up or changed networks.
    pub fn network_changed(&self) {
        for running in &lock(&self.shared.tunnels).running {
            running.network.send_replace(());
        }
    }

    fn cancel_all(&self) -> Vec<watch::Receiver<bool>> {
        let _runtime = enter();
        let tunnels = lock(&self.shared.tunnels);
        tunnels.running.iter().for_each(|running| running.stop.cancel());
        tunnels.running.iter().map(|running| running.done.clone()).collect()
    }

    /// Returns once nothing is left of them, such as before the app ends.
    pub async fn stop_all(&self) {
        for mut done in self.cancel_all() {
            let _ = done.wait_for(|done| *done).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tunnel(forwards: Vec<Forward>) -> SavedTunnel {
        let through = vec![Jump { host: "bastion".into(), user: "me".into(), ..Jump::default() }];
        SavedTunnel { id: "1".into(), through, forwards, ..Default::default() }
    }

    #[test]
    fn keeps_its_format() {
        let mut saved = tunnel(vec![
            Forward::parse(ForwardKind::Local, "5433", "database.internal:5432").unwrap(),
            Forward::parse(ForwardKind::Dynamic, "", "").unwrap(),
        ]);
        saved.name = "Production Database".into();
        saved.through.insert(0, Jump::saved("ABC"));
        let text = r#"{"id":"1","name":"Production Database",
            "through":[{"server":"ABC"},{"host":"bastion","user":"me"}],
            "forwards":[{"kind":"local","listenPort":5433,"host":"database.internal","port":5432},
            {"kind":"dynamic"}],"startsWithApp":false}"#;
        let expected: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(serde_json::to_value(&saved).unwrap(), expected);
        assert_eq!(serde_json::from_str::<SavedTunnel>(text).unwrap(), saved);
    }

    #[test]
    fn says_where_it_leads() {
        let forward = |kind, listen: &str, to: &str| Forward::parse(kind, listen, to).unwrap();
        let report = |forwards| TunnelReport::new(tunnel(forwards), None, &[]);

        let local = report(vec![forward(ForwardKind::Local, "5433", "db:5432")]);
        assert_eq!((local.title.as_str(), local.phase), ("db:5432", TunnelPhase::Stopped));
        assert_eq!(local.summary, "127.0.0.1:5433 → db:5432");
        assert_eq!(local.local_address.as_deref(), Some("127.0.0.1:5433"));

        let others = report(vec![
            forward(ForwardKind::Remote, "8080", "localhost:80"),
            forward(ForwardKind::Dynamic, "0.0.0.0:1080", ""),
            forward(ForwardKind::Local, "", "[::1]:80"),
        ]);
        let lines = [
            "bastion, port 8080 → localhost:80",
            "SOCKS proxy on 0.0.0.0:1080",
            "Automatic port → [::1]:80",
        ];
        assert_eq!(others.summary, lines.join("\n"));
        assert_eq!(others.local_address.as_deref(), Some("127.0.0.1:1080"));

        // Ports are only known while they are open.
        let shown = |status| {
            let automatic = tunnel(vec![forward(ForwardKind::Local, "", "db:80")]);
            let state = TunnelState { status, ports: vec![40000], problem: None };
            TunnelReport::new(automatic, Some(&state), &[]).local_address
        };
        assert_eq!(shown(TunnelStatus::Connected).as_deref(), Some("127.0.0.1:40000"));
        assert_eq!(shown(TunnelStatus::Stopped), None);
        assert_eq!(shown(TunnelStatus::Failed(Error::new(ErrorKind::LocalIo, "no"))), None);
    }

    #[test]
    fn nobody_else_gets_in_by_accident() {
        let forward = Forward::parse(ForwardKind::Local, "0.0.0.0:80", "db:80").unwrap();
        assert!(tunnel(vec![forward.clone()]).validate(&[]).is_err());
        let exposed = tunnel(vec![Forward { is_exposed: true, ..forward.clone() }]);
        assert!(exposed.validate(&[]).is_ok());
        let mut renamed = SavedTunnel { name: "New".into(), ..tunnel(vec![forward.clone()]) };
        renamed.keep_consent(&exposed);
        assert_eq!(renamed.forwards, exposed.forwards);
        for (listen, to) in [("0.0.0.0:81", "db:80"), ("0.0.0.0:80", "db:22")] {
            let another = Forward::parse(ForwardKind::Local, listen, to).unwrap();
            let mut more = tunnel(vec![forward.clone(), another]);
            more.keep_consent(&exposed);
            assert!(more.is_open_to_others(), "{listen} to {to} is something else");
        }
        assert!(tunnel(vec![]).validate(&[]).is_err());
        let mut lost = tunnel(vec![Forward::parse(ForwardKind::Dynamic, "", "").unwrap()]);
        assert!(lost.validate(&[]).is_ok());
        lost.through = vec![Jump::saved("gone")];
        assert!(lost.validate(&[]).is_err());
        lost.through.clear();
        assert!(lost.validate(&[]).is_err());
    }

    #[test]
    fn removing_a_failing_tunnel_never_leaves_a_failed_entry_behind() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        struct Count(AtomicUsize);
        impl TunnelObserver for Count {
            fn tunnels_changed(&self) {
                self.0.fetch_add(1, SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let observer = Arc::new(Count(AtomicUsize::new(0)));
        let center = TunnelCenter::open(dir.path(), observer.clone());
        let saved = tunnel(vec![Forward::parse(ForwardKind::Dynamic, "", "").unwrap()]);
        let failed = TunnelState {
            status: TunnelStatus::Failed(Error::new(ErrorKind::Unreachable, "gone")),
            ports: vec![0],
            problem: None,
        };
        let insert_running = |number: u64| {
            let (_, done) = watch::channel(false);
            let (network, _) = watch::channel(());
            let running = Running {
                id: saved.id.clone(),
                address: None,
                forwards: saved.forwards.clone(),
                state: TunnelState {
                    status: TunnelStatus::Connecting,
                    ports: vec![0],
                    problem: None,
                },
                stop: CancellationToken::new(),
                done,
                number,
                network,
            };
            lock(&center.shared.tunnels).running.push(running);
        };

        // Failure finishes first, then remove drops the failed entry immediately.
        center.save(saved.clone(), &[]).unwrap();
        insert_running(1);
        let before = observer.0.load(SeqCst);
        center.shared.ended(1, failed.clone());
        assert_eq!(observer.0.load(SeqCst), before + 1);
        assert_eq!(center.reports(&[])[0].phase, TunnelPhase::Failed);
        center.remove(&saved.id).unwrap();
        assert!(lock(&center.shared.tunnels).running.is_empty());

        // Remove happens first while connecting, then failure finishes and drops the unlisted entry.
        center.save(saved.clone(), &[]).unwrap();
        insert_running(2);
        center.remove(&saved.id).unwrap();
        assert_eq!(lock(&center.shared.tunnels).running.len(), 1);
        assert!(lock(&center.shared.tunnels).running[0].stop.is_cancelled());
        center.shared.ended(2, failed);
        assert!(lock(&center.shared.tunnels).running.is_empty());
    }
}
