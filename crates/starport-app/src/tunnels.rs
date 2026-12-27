//! Ports that lead through SSH servers, as long as the app is running.

use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use starport_client::{
    JumpChoices, Running, SavedTunnel, SshSetup, TunnelCenter, TunnelObserver, TunnelReport,
};
use starport_core::{Forward, Result};

use crate::{App, Change, SavedServer, WeakApp, questions::Questions, run};

impl TunnelObserver for WeakApp {
    fn tunnels_changed(&self) {
        self.changed(Change::Tunnels);
    }
}

pub fn open(folder: &Path, app: WeakApp) -> TunnelCenter {
    TunnelCenter::open(folder, Arc::new(app))
}

impl App {
    /// In the order in which they were added.
    pub fn tunnels(&self) -> Vec<TunnelReport> {
        self.0.tunnels.reports(&self.known_servers())
    }

    /// To be filled in.
    pub fn new_tunnel(&self) -> SavedTunnel {
        let id = uuid::Uuid::new_v4().to_string();
        SavedTunnel { id, forwards: vec![Forward::default()], ..SavedTunnel::default() }
    }

    /// The SSH servers that a tunnel could go to.
    pub fn tunnel_servers(&self, tunnel: &SavedTunnel) -> JumpChoices {
        JumpChoices::new(None, &tunnel.through, &self.known_servers(), false)
    }

    /// Whether there would be anything wrong with it, apart from being open to others.
    pub fn check_tunnel(&self, tunnel: &SavedTunnel) -> Result<()> {
        let mut tunnel = tunnel.clone();
        tunnel.expose();
        tunnel.validate(&self.known_servers())
    }

    /// Adds the tunnel, or updates the one with the same identity. Fails if it could never work.
    pub fn save_tunnel(&self, tunnel: SavedTunnel) -> Result<()> {
        let known = self.known_servers();
        tunnel.validate(&known)?;
        let id = tunnel.id.clone();
        if self.0.tunnels.save(tunnel, &known)? {
            self.start_tunnel(&id);
        }
        Ok(())
    }

    /// Those that went through a server that is somewhere else now follow it there.
    pub(crate) fn tunnel_servers_changed(&self) {
        for id in self.0.tunnels.servers_changed(&self.known_servers()) {
            self.start_tunnel(&id);
        }
    }

    /// Also stops it.
    pub fn remove_tunnel(&self, id: &str) -> Result<()> {
        self.0.tunnels.remove(id)
    }

    /// Whatever goes wrong is to be found in the report.
    pub fn start_tunnel(&self, id: &str) {
        let known = self.known_servers();
        let reports = self.0.tunnels.reports(&known);
        let Some(report) = reports.into_iter().find(|report| report.tunnel.id == id) else {
            return;
        };
        // Questions are about its SSH server.
        let host = report.server.unwrap_or(report.title);
        let server = Arc::new(Mutex::new(SavedServer { host, ..SavedServer::default() }));
        let questions = Arc::new(Questions { server, app: self.downgrade() });
        let ssh = SshSetup { config_file: self.0.ssh_config.clone(), own: None };
        self.0.tunnels.start(id, &known, ssh, questions);
    }

    pub fn stop_tunnel(&self, id: &str) {
        self.0.tunnels.stop(id);
    }

    /// For when the app has started.
    pub fn start_wanted_tunnels(&self) {
        for report in self.tunnels() {
            if report.tunnel.starts_with_app {
                self.start_tunnel(&report.tunnel.id);
            }
        }
    }

    /// For when the app is about to end.
    pub fn stop_tunnels(&self) -> Running<()> {
        let app = self.clone();
        run(async move {
            app.0.tunnels.stop_all().await;
            Ok(())
        })
    }
}
