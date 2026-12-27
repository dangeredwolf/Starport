//! The containers of tests/servers, and how to look into them without any of the clients.

use std::{
    io::{self, Error},
    net::Ipv6Addr,
    ops::RangeInclusive,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use clap::ValueEnum;

use crate::common::{Link, Proxy};

pub const USER: &str = "alice";
pub const PASSWORD: &str = "wonderland";
pub const REGION: &str = "wonderland-1";

#[derive(Clone, Copy, ValueEnum, Debug, PartialEq, Eq)]
pub enum Protocol {
    Ftp,
    Ftps,
    S3,
    Webdav,
    Smb,
    Nfs,
}

impl Protocol {
    /// All clients have to get along with it. That rules out FTP servers that insist on reusing TLS
    /// sessions, and WebDAV with digest logins.
    fn service(self) -> &'static str {
        match self {
            Self::Ftp => "vsftpd-plain",
            Self::Ftps => "pureftpd",
            Self::S3 => "versitygw",
            Self::Webdav => "apache",
            Self::Smb => "samba",
            Self::Nfs => "nfs-kernel",
        }
    }

    fn port(self) -> u16 {
        match self {
            Self::Ftp => 2124,
            Self::Ftps => 2123,
            Self::S3 => 2126,
            Self::Webdav => 2131,
            Self::Smb => 2128,
            Self::Nfs => 2140,
        }
    }

    /// Where FTP servers expect connections for data.
    fn data_ports(self) -> Option<RangeInclusive<u16>> {
        match self {
            Self::Ftp => Some(30030..=30039),
            Self::Ftps => Some(30040..=30079),
            _ => None,
        }
    }

    /// The folder that clients work in, as the container sees it.
    fn disk(self) -> &'static str {
        match self {
            Self::Ftp | Self::Ftps | Self::Smb => "/home/alice",
            Self::S3 => "/srv/s3/files",
            Self::Webdav => "/srv/dav/top/files",
            Self::Nfs => "/srv/data",
        }
    }
}

/// Where clients connect to.
pub struct Address {
    pub protocol: Protocol,
    /// Ready for URLs, so IPv6 addresses are in brackets.
    pub host: &'static str,
    pub port: u16,
    pub mount_port: u16,
}

impl Address {
    /// Opens the way to the server, with `delay` in each direction. Proxies last until the end.
    pub async fn open(protocol: Protocol, delay: Duration) -> io::Result<Self> {
        let (port, mount_port) = (protocol.port(), 2141);
        if delay.is_zero() {
            return Ok(Self { protocol, host: "127.0.0.1", port, mount_port });
        }
        let link = Link { delay, ..Default::default() };
        if let Some(data) = protocol.data_ports() {
            for port in data.chain([port]) {
                Proxy::start_beside(port, link).await.map_err(|error| {
                    Error::other(format!(
                        "cannot listen on {}:{port}: {error}",
                        Ipv6Addr::LOCALHOST
                    ))
                })?;
            }
            return Ok(Self { protocol, host: "[::1]", port, mount_port });
        }
        let port = Proxy::start(port, link).await.port;
        let mount_port = match protocol {
            Protocol::Nfs => Proxy::start(mount_port, link).await.port,
            _ => mount_port,
        };
        Ok(Self { protocol, host: "127.0.0.1", port, mount_port })
    }
}

/// Containers of our own, which go away in the end.
pub struct Servers(());

fn compose() -> Command {
    let mut command = Command::new("docker");
    command
        .args(["compose", "--project-name", "starport-bench", "--file"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/servers/compose.yaml"))
        .stdin(Stdio::null());
    command
}

fn check(status: std::process::ExitStatus, what: &str) -> io::Result<()> {
    if status.success() { Ok(()) } else { Err(Error::other(format!("{what} failed: {status}"))) }
}

impl Servers {
    pub fn start(protocols: &[Protocol]) -> io::Result<Self> {
        // Before starting them, as some may have started when others fail.
        let servers = Self(());
        let status = compose()
            .args(["up", "--build", "--detach"])
            .args(protocols.iter().map(|protocol| protocol.service()))
            .stdout(io::stderr())
            .status()?;
        check(status, "docker compose up (are the ports of tests/servers taken?)")?;
        Ok(servers)
    }

    /// Fetches what is in a folder on the server, to compare it with what should be there.
    pub fn fetch(&self, protocol: Protocol, folder: &str, to: &Path) -> io::Result<()> {
        let mut pack = compose()
            .args(["exec", "-T", protocol.service(), "tar", "-cf", "-"])
            // Apache keeps properties there, such as times that clients have set.
            .args(["--exclude", ".DAV", "-C"])
            .arg(format!("{}/{folder}", protocol.disk()))
            .arg(".")
            .stdout(Stdio::piped())
            .spawn()?;
        let unpacked = Command::new("tar")
            .args(["-xf", "-", "-C"])
            .arg(to)
            .stdin(pack.stdout.take().unwrap())
            .status();
        check(pack.wait()?, "reading from the container")?;
        check(unpacked?, "tar")
    }

    pub fn remove(&self, protocol: Protocol, folder: &str) -> io::Result<()> {
        let status = compose()
            .args(["exec", "-T", protocol.service(), "rm", "-rf"])
            .arg(format!("{}/{folder}", protocol.disk()))
            .status()?;
        check(status, "cleaning up in the container")
    }
}

impl Drop for Servers {
    fn drop(&mut self) {
        // Docker leaves the container with the NFS server of the kernel if it is not given some time.
        let _ =
            compose().args(["down", "--timeout", "10", "--volumes"]).stdout(io::stderr()).status();
    }
}
