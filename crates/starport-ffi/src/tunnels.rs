//! Ports that lead through SSH servers. Phones do not let apps go on for long enough to be of any use there.

use std::{path::Path, sync::Arc};

use starport_client::caught_now;
use starport_core::Forward;

use crate::{Jump, KnownServer, Prompter, Questions, Result, SshSetup, server::known_servers};

pub use starport_client::TunnelPhase;
pub use starport_core::ForwardKind;

#[uniffi::remote(Enum)]
pub enum ForwardKind {
    /// A port on this computer leads to a host that the SSH server can reach.
    Local,
    /// A port on the SSH server leads to a host that this computer can reach.
    Remote,
    /// A port on this computer is a SOCKS proxy.
    Dynamic,
}

/// One of the ports of a tunnel, the way it is typed.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TunnelForward {
    pub kind: ForwardKind,
    /// A port, or an address like `127.0.0.1:5433`. Empty for any port that is free.
    pub listen: String,
    /// Such as `database.internal:5432`. Not for `Dynamic`.
    pub destination: String,
    /// The user has agreed to let other computers connect, see `is_open_to_others`.
    pub is_exposed: bool,
}

impl TunnelForward {
    fn parse(&self) -> Result<Forward> {
        let forward = Forward::parse(self.kind, &self.listen, &self.destination)?;
        Ok(Forward { is_exposed: self.is_exposed, ..forward })
    }
}

impl From<&Forward> for TunnelForward {
    fn from(forward: &Forward) -> Self {
        Self {
            kind: forward.kind,
            listen: forward.listen_text(),
            destination: forward.destination_text(),
            is_exposed: forward.is_exposed,
        }
    }
}

#[uniffi::export]
impl TunnelForward {
    /// Whether other computers could connect, which has to be allowed by the user. The rest of it may still be
    /// missing.
    pub fn is_open_to_others(&self) -> bool {
        // The one that needs nothing else.
        let forward = Forward::parse(ForwardKind::Dynamic, &self.listen, "");
        forward.is_ok_and(|forward| forward.is_open_to_others())
    }
}

/// Never contains secrets.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SavedTunnel {
    pub id: String,
    /// May be empty.
    pub name: String,
    /// The SSH server that the tunnel ends at, after those on the way there.
    pub through: Vec<Jump>,
    pub forwards: Vec<TunnelForward>,
    /// Connect it when the app starts.
    pub starts_with_app: bool,
}

impl SavedTunnel {
    fn parse(self) -> Result<starport_client::SavedTunnel> {
        let Self { id, name, through, forwards, starts_with_app } = self;
        let forwards = forwards.iter().map(TunnelForward::parse).collect::<Result<_>>()?;
        Ok(starport_client::SavedTunnel { id, name, through, forwards, starts_with_app })
    }
}

#[uniffi::export]
impl SavedTunnel {
    /// Fails if there is anything wrong with it, apart from being open to others.
    pub fn check(&self, known: Vec<KnownServer>) -> Result<()> {
        let mut tunnel = self.clone().parse()?;
        tunnel.expose();
        Ok(tunnel.validate(&known_servers(known))?)
    }
}

impl From<starport_client::SavedTunnel> for SavedTunnel {
    fn from(tunnel: starport_client::SavedTunnel) -> Self {
        let starport_client::SavedTunnel { id, name, through, forwards, starts_with_app } = tunnel;
        let forwards = forwards.iter().map(Into::into).collect();
        Self { id, name, through, forwards, starts_with_app }
    }
}

#[uniffi::remote(Enum)]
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
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Eq)]
pub struct TunnelReport {
    pub tunnel: SavedTunnel,
    pub title: String,
    pub phase: TunnelPhase,
    /// Whether there is something to stop.
    pub is_active: bool,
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

impl From<starport_client::TunnelReport> for TunnelReport {
    fn from(report: starport_client::TunnelReport) -> Self {
        let is_active = report.is_active();
        let starport_client::TunnelReport {
            tunnel,
            title,
            phase,
            status,
            problem,
            summary,
            server,
            local_address,
        } = report;
        let tunnel = tunnel.into();
        Self { tunnel, title, phase, is_active, status, problem, summary, server, local_address }
    }
}

/// Implemented by the app. Called from any thread, and should not take long.
#[uniffi::export(with_foreign)]
pub trait TunnelObserver: Send + Sync {
    /// One of the reports is a different one now.
    fn tunnels_changed(&self);
}

struct Observer(Arc<dyn TunnelObserver>);

impl starport_client::TunnelObserver for Observer {
    fn tunnels_changed(&self) {
        let _ = caught_now(|| self.0.tunnels_changed());
    }
}

/// All tunnels of the app, and the file that they are in.
#[derive(uniffi::Object)]
pub struct TunnelCenter(Arc<starport_client::TunnelCenter>);

#[uniffi::export]
impl TunnelCenter {
    /// `folder` is where the app keeps its own files.
    #[uniffi::constructor]
    pub fn new(folder: String, observer: Arc<dyn TunnelObserver>) -> Self {
        let observer = Arc::new(Observer(observer));
        Self(Arc::new(starport_client::TunnelCenter::open(Path::new(&folder), observer)))
    }

    /// In the order in which they were added.
    pub fn reports(&self, known: Vec<KnownServer>) -> Vec<TunnelReport> {
        let known = known_servers(known);
        self.0.reports(&known).into_iter().map(Into::into).collect()
    }

    /// Adds the tunnel, or updates the one with the same identity. Fails if it could never work. If it leads
    /// somewhere else now, it is stopped. Returns whether that has happened, as it is probably to be started
    /// again.
    pub fn save(&self, tunnel: SavedTunnel, known: Vec<KnownServer>) -> Result<bool> {
        let (tunnel, known) = (tunnel.parse()?, known_servers(known));
        tunnel.validate(&known)?;
        Ok(self.0.save(tunnel, &known)?)
    }

    /// Call when these servers are not what they were. Stops those tunnels that lead somewhere else now, and
    /// returns their identities, as they are probably to be started again.
    pub fn servers_changed(&self, known: Vec<KnownServer>) -> Vec<String> {
        self.0.servers_changed(&known_servers(known))
    }

    /// Also stops it.
    pub fn remove(&self, id: String) -> Result<()> {
        Ok(self.0.remove(&id)?)
    }

    /// What goes wrong from here on is to be found in the report.
    pub fn start(
        &self,
        id: String,
        known: Vec<KnownServer>,
        ssh: SshSetup,
        prompter: Arc<dyn Prompter>,
    ) {
        let prompter = Arc::new(Questions(prompter));
        self.0.start(&id, &known_servers(known), ssh.into(), prompter);
    }

    pub fn stop(&self, id: String) {
        self.0.stop(&id);
    }

    /// The computer woke up or changed networks.
    pub fn network_changed(&self) {
        self.0.network_changed();
    }

    /// Returns once nothing is left of them, such as before the app ends.
    pub async fn stop_all(&self) {
        let center = self.0.clone();
        let _ = starport_client::run(async move {
            center.stop_all().await;
            Ok(())
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_before_everything_is_typed() {
        let forward = |listen: &str, destination: &str| TunnelForward {
            kind: ForwardKind::Local,
            listen: listen.into(),
            destination: destination.into(),
            is_exposed: false,
        };
        assert!(forward("0.0.0.0:80", "").is_open_to_others());
        assert!(forward("0.0.0.0:80", "db:5432").is_open_to_others());
        for own in ["", "80", "127.0.0.1:80", "localhost:80"] {
            assert!(!forward(own, "").is_open_to_others(), "{own}");
        }
    }
}
