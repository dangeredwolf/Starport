//! How to ask each client for the same transfer. They keep their defaults, except for what it
//! takes to log in and to accept the certificates of the test servers.

use std::{env, io, path::Path, process::Stdio};

use clap::ValueEnum;
use tokio::process::Command;

use crate::{
    files::{Direction, Workload},
    servers::{Address, PASSWORD, Protocol, REGION, USER},
};

/// PASSWORD, the way rclone wants it: `rclone obscure wonderland`. This is not encryption.
const OBSCURED: &str = "SXofOhttg8i-BVZQCrGSee-fw7gLNEFhJOY";

#[derive(Clone, Copy, ValueEnum, Debug, PartialEq, Eq)]
pub enum Client {
    Starport,
    Curl,
    Lftp,
    Rclone,
    Duck,
    Aws,
    S5cmd,
    Smbclient,
    NfsCp,
}

/// One transfer. `local` and `remote` are the file or folder itself on either side.
pub struct Job<'a> {
    pub address: &'a Address,
    pub direction: Direction,
    pub workload: Workload,
    pub local: &'a Path,
    /// Below the folder that the server shares, without a slash at the start.
    pub remote: &'a str,
    /// An empty folder for settings, so that nobody finds the user's.
    pub home: &'a Path,
}

impl Client {
    pub fn program(self) -> &'static str {
        match self {
            Self::Starport => env!("CARGO_BIN_EXE_starport"),
            Self::Curl => "curl",
            Self::Lftp => "lftp",
            Self::Rclone => "rclone",
            Self::Duck => "duck",
            Self::Aws => "aws",
            Self::S5cmd => "s5cmd",
            Self::Smbclient => "smbclient",
            Self::NfsCp => "nfs-cp",
        }
    }

    pub fn is_installed(self) -> bool {
        self == Self::Starport
            || env::split_paths(&env::var_os("PATH").unwrap_or_default())
                .any(|dir| dir.join(self.program()).is_file())
    }

    pub fn supports(self, protocol: Protocol, workload: Workload) -> bool {
        use Protocol::*;
        let one_file = !matches!(workload, Workload::Tree);
        match self {
            Self::Starport => true,
            Self::Curl => matches!(protocol, Ftp | Ftps | Webdav) && one_file,
            Self::Lftp => matches!(protocol, Ftp | Ftps),
            Self::Rclone => protocol != Nfs,
            // It connects to port 443 for S3, whatever the URL says.
            Self::Duck => !matches!(protocol, S3 | Nfs),
            Self::Aws | Self::S5cmd => protocol == S3,
            Self::Smbclient => protocol == Smb,
            Self::NfsCp => protocol == Nfs && one_file,
        }
    }

    pub fn command(self, job: &Job) -> io::Result<Command> {
        let mut command = Command::new(self.program());
        command
            .env("HOME", job.home)
            .env_remove("STARPORT_LOG")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        match self {
            Self::Starport => {
                let remote = match job.direction {
                    // It wants the folder to upload into.
                    Direction::Upload => parent(job.remote),
                    Direction::Download => job.remote,
                };
                starport(&mut command, job.address, job.home)?;
                let location = location(job.address, remote);
                match job.direction {
                    Direction::Upload => command.arg("put").arg(job.local).arg(location),
                    Direction::Download => command.arg("get").arg(location).arg(job.local),
                };
            }
            Self::Curl => curl(&mut command, job),
            Self::Lftp => lftp(&mut command, job),
            Self::Rclone => rclone(&mut command, job),
            Self::Duck => duck(&mut command, job),
            Self::Aws | Self::S5cmd => s3(&mut command, self, job),
            Self::Smbclient => smbclient(&mut command, job),
            Self::NfsCp => nfs_cp(&mut command, job),
        }
        Ok(command)
    }
}

fn parent(remote: &str) -> &str {
    remote.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn is_tree(job: &Job) -> bool {
    matches!(job.workload, Workload::Tree)
}

/// Everything that comes before the subcommand.
pub fn starport(command: &mut Command, address: &Address, home: &Path) -> io::Result<()> {
    // The answer to whether the certificate should be trusted: once.
    let answer = home.join("answer");
    std::fs::write(&answer, "o\n")?;
    command
        .env("STARPORT_PASSWORD", PASSWORD)
        .stdin(std::fs::File::open(answer)?)
        .args(["--region", REGION, "--mount-port"])
        .arg(address.mount_port.to_string());
    Ok(())
}

/// The URL that Starport knows something on the server by.
pub fn location(address: &Address, remote: &str) -> String {
    let (scheme, user, share) = match address.protocol {
        Protocol::Ftp => ("ftp+insecure", USER, "/~"),
        Protocol::Ftps => ("ftp", USER, "/~"),
        Protocol::S3 => ("s3", USER, "/files"),
        Protocol::Webdav => ("dav+insecure", USER, "/files"),
        // The server does not insist on encryption, and other clients do not ask for it.
        Protocol::Smb => ("smb+insecure", USER, "/files"),
        Protocol::Nfs => ("nfs", "1000:1000", "/srv/data"),
    };
    format!("{scheme}://{user}@{}:{}{share}/{remote}", address.host, address.port)
}

fn curl(command: &mut Command, job: &Job) {
    let Address { protocol, host, port, .. } = job.address;
    let base = match protocol {
        Protocol::Webdav => format!("http://{host}:{port}/files"),
        _ => format!("ftp://{host}:{port}"),
    };
    command.args(["-q", "--silent", "--show-error", "--fail"]);
    command.args(["--user", &format!("{USER}:{PASSWORD}")]);
    if *protocol == Protocol::Ftps {
        command.args(["--ssl-reqd", "--insecure"]);
    }
    command.arg(match job.direction {
        Direction::Upload => "--upload-file",
        Direction::Download => "--output",
    });
    command.arg(job.local).arg(format!("{base}/{}", job.remote));
}

fn lftp(command: &mut Command, job: &Job) {
    let Address { protocol, host, port, .. } = job.address;
    let tls = match protocol {
        Protocol::Ftps => "set ftp:ssl-force yes; set ssl:verify-certificate no",
        _ => "set ftp:ssl-allow no",
    };
    let (local, remote) = (job.local.display(), job.remote);
    let transfer = match (job.direction, is_tree(job)) {
        (Direction::Upload, false) => format!("put {local} -o {remote}"),
        (Direction::Upload, true) => format!("mirror --reverse {local} {remote}"),
        (Direction::Download, false) => format!("get {remote} -o {local}"),
        (Direction::Download, true) => format!("mirror {remote} {local}"),
    };
    command.arg("-c").arg(format!(
        "set cmd:fail-exit yes; {tls}; open -u {USER},{PASSWORD} ftp://{host}:{port}; {transfer}"
    ));
}

fn rclone(command: &mut Command, job: &Job) {
    let Address { protocol, host, port, .. } = job.address;
    let bare = host.trim_matches(['[', ']']);
    command.args(["copyto", "--config", "/dev/null"]);
    let (backend, share) = match protocol {
        Protocol::Ftp | Protocol::Ftps => {
            command.args(["--ftp-host", host, "--ftp-port", &port.to_string()]);
            command.args(["--ftp-user", USER, "--ftp-pass", OBSCURED]);
            if *protocol == Protocol::Ftps {
                command.args(["--ftp-explicit-tls", "--ftp-no-check-certificate"]);
            }
            ("ftp", "")
        }
        Protocol::S3 => {
            command.args(["--s3-provider", "Other", "--s3-region", REGION]);
            command.args(["--s3-endpoint", &format!("https://{host}:{port}")]);
            command.args(["--s3-access-key-id", USER, "--s3-secret-access-key", PASSWORD]);
            // It asks for the bucket to be created before the first upload, which has to name the region.
            command.args(["--s3-location-constraint", REGION, "--no-check-certificate"]);
            ("s3", "files/")
        }
        Protocol::Webdav => {
            command.args(["--webdav-url", &format!("http://{host}:{port}/files")]);
            command.args(["--webdav-user", USER, "--webdav-pass", OBSCURED]);
            ("webdav", "")
        }
        Protocol::Smb => {
            command.args(["--smb-host", bare, "--smb-port", &port.to_string()]);
            command.args(["--smb-user", USER, "--smb-pass", OBSCURED]);
            ("smb", "files/")
        }
        Protocol::Nfs => unreachable!("rclone has no NFS client"),
    };
    let remote = format!(":{backend}:{share}{}", job.remote);
    match job.direction {
        Direction::Upload => command.arg(job.local).arg(remote),
        Direction::Download => command.arg(remote).arg(job.local),
    };
}

fn duck(command: &mut Command, job: &Job) {
    let Address { protocol, host, port, .. } = job.address;
    let (scheme, share) = match protocol {
        Protocol::Ftp => ("ftp", "/home/alice"),
        Protocol::Ftps => ("ftps", ""),
        Protocol::Webdav => ("dav", "/files"),
        Protocol::Smb => ("smb", "/files"),
        Protocol::S3 | Protocol::Nfs => unreachable!("duck cannot connect to these servers"),
    };
    let slash = if is_tree(job) { "/" } else { "" };
    command
        .env("JAVA_TOOL_OPTIONS", format!("-Duser.home={}", job.home.display()))
        .args(["--quiet", "--nokeychain", "--assumeyes", "--retry", "0"])
        .args(["--username", USER, "--password", PASSWORD])
        .arg(match job.direction {
            Direction::Upload => "--upload",
            Direction::Download => "--download",
        })
        .arg(format!("{scheme}://{host}:{port}{share}/{}{slash}", job.remote))
        .arg(job.local);
}

fn s3(command: &mut Command, client: Client, job: &Job) {
    let Address { host, port, .. } = job.address;
    command
        .env("AWS_ACCESS_KEY_ID", USER)
        .env("AWS_SECRET_ACCESS_KEY", PASSWORD)
        .env("AWS_REGION", REGION)
        .env_remove("AWS_PROFILE")
        .env_remove("AWS_SESSION_TOKEN")
        .env("AWS_CONFIG_FILE", "/dev/null")
        .env("AWS_SHARED_CREDENTIALS_FILE", "/dev/null")
        .args(["--endpoint-url", &format!("https://{host}:{port}"), "--no-verify-ssl"]);
    let (mut local, mut remote) =
        (job.local.display().to_string(), format!("s3://files/{}", job.remote));
    if client == Client::Aws {
        command.args(["s3", "cp"]);
        if is_tree(job) {
            command.arg("--recursive");
        }
    } else {
        command.arg("cp");
        if is_tree(job) {
            local.push('/');
            remote.push_str(match job.direction {
                Direction::Upload => "/",
                Direction::Download => "/*",
            });
        }
    }
    match job.direction {
        Direction::Upload => command.args([local, remote]),
        Direction::Download => command.args([remote, local]),
    };
}

fn smbclient(command: &mut Command, job: &Job) {
    let Address { host, port, .. } = job.address;
    let folder = job.local.parent().unwrap().display();
    let name = job.local.file_name().unwrap().display();
    let transfer = match (job.direction, is_tree(job)) {
        (Direction::Upload, false) => format!("put {name}"),
        (Direction::Upload, true) => format!("mput {name}"),
        (Direction::Download, false) => format!("get {name}"),
        (Direction::Download, true) => format!("mget {name}"),
    };
    command
        .arg(format!("//{host}/files"))
        .args(["--configfile", "/dev/null", "--port", &port.to_string()])
        .args(["--user", &format!("{USER}%{PASSWORD}"), "--command"])
        .arg(format!(
            "lcd {folder}; cd {}; recurse ON; prompt OFF; {transfer}",
            parent(job.remote)
        ));
}

fn nfs_cp(command: &mut Command, job: &Job) {
    let Address { host, port, mount_port, .. } = job.address;
    let remote = format!(
        "nfs://{host}/srv/data/{}?version=3&nfsport={port}&mountport={mount_port}&uid=1000&gid=1000",
        job.remote
    );
    match job.direction {
        Direction::Upload => command.arg(job.local).arg(remote),
        Direction::Download => command.arg(remote).arg(job.local),
    };
}
