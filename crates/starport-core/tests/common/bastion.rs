//! An SSH server that has no files and takes a password.

use std::{
    collections::HashMap,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use russh::{
    ChannelId, MethodKind,
    keys::decode_secret_key,
    server::{self, Auth, ChannelOpenHandle, Server as _},
};
use tokio::net::{TcpListener, TcpStream};

/// Sends everything to where it belongs, and nothing directly: a server that is reached without going through
/// the others would not be found.
#[derive(Clone)]
pub struct Bastion {
    pub password: &'static str,
    /// What is behind it, as seen from there. Port 0 stands for the one that was asked for.
    pub names: Arc<HashMap<String, u16>>,
    pub logins: Arc<AtomicUsize>,
    pub opened: Arc<Mutex<Vec<String>>>,
    /// Never says whether a password is right.
    pub is_stuck: bool,
}

pub struct Running {
    pub port: u16,
    /// Not every test looks into it.
    #[allow(dead_code)]
    pub bastion: Bastion,
    /// All of its connections end with this.
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Bastion {
    pub async fn start(password: &'static str, names: &[(&str, u16)]) -> Running {
        Self::start_as(password, names, false).await
    }

    pub async fn start_as(
        password: &'static str,
        names: &[(&str, u16)],
        is_stuck: bool,
    ) -> Running {
        let names = names.iter().map(|(name, port)| ((*name).to_owned(), *port)).collect();
        let (logins, opened) = Default::default();
        let mut bastion = Self { password, names: Arc::new(names), logins, opened, is_stuck };
        let running = bastion.clone();
        let key = {
            let text =
                starport_core::sftp::generate_key("bastion", starport_core::sftp::KeyKind::Ed25519)
                    .unwrap();
            decode_secret_key(&text, None).unwrap()
        };
        let config = Arc::new(server::Config {
            keys: vec![key],
            nodelay: true,
            auth_rejection_time: Duration::from_millis(1),
            ..Default::default()
        });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (_stop, stopped) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::select! {
                _ = bastion.run_on_socket(config, &listener) => {}
                _ = stopped => {}
            }
        });
        Running { port, bastion: running, _stop }
    }
}

impl server::Server for Bastion {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        self.clone()
    }
}

impl server::Handler for Bastion {
    type Error = russh::Error;

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, russh::Error> {
        if self.is_stuck {
            std::future::pending::<()>().await;
        }
        if password != self.password {
            let proceed_with_methods = Some((&[MethodKind::Password][..]).into());
            return Ok(Auth::Reject { proceed_with_methods, partial_success: false });
        }
        self.logins.fetch_add(1, SeqCst);
        Ok(Auth::Accept)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: russh::Channel<server::Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), russh::Error> {
        self.opened.lock().unwrap().push(format!("{host}:{port}"));
        let port = self.names.get(host).map(|known| if *known == 0 { port as u16 } else { *known });
        let Some(port) = port else {
            reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            let Ok(mut server) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await else {
                return;
            };
            server.set_nodelay(true).unwrap();
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut server).await;
        });
        Ok(())
    }

    async fn data(
        &mut self,
        _: ChannelId,
        _: &[u8],
        _: &mut server::Session,
    ) -> Result<(), russh::Error> {
        Ok(())
    }
}
