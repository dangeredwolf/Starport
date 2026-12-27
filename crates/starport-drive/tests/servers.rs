//! Drives of servers that have their own idea of what a file is. They run in containers: use
//! tests/servers/run.sh
#![cfg(unix)]

#[path = "../../starport-core/tests/common/mod.rs"]
mod common;
mod system;

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use common::noise;
use starport_client::{Address, Answer, Client, Prompter, SecretPurpose, SshSetup};
use starport_core::{RemotePath, Secret, SecretRequest, Tally, TrustDecision, TrustQuestion};
use starport_drive::{Drive, Observer, Pace};
use system::*;

struct Knows(&'static str);

#[async_trait]
impl Prompter for Knows {
    async fn saved_secret(&self, _: &SecretPurpose) -> Option<Secret> {
        Some(self.0.to_owned().into())
    }
    async fn save_secret(&self, _: &SecretPurpose, _: &Secret) {}
    async fn secret(&self, _: SecretRequest, _: Option<String>) -> Option<Answer> {
        None
    }
    async fn is_trusted(&self, _: &TrustQuestion) -> bool {
        false
    }
    async fn trust(&self, _: TrustQuestion, _: Option<String>) -> TrustDecision {
        TrustDecision::Once
    }
    async fn connected(&self) {}
}

struct Quiet;

impl Observer for Quiet {
    fn folder_changed(&self, _: &RemotePath) {}
    fn moved(&self, _: &RemotePath, _: &RemotePath, _: bool) {}
    fn status_changed(&self) {}
    fn kept_both(&self, file: &RemotePath, _: &RemotePath) {
        panic!("nobody else has changed {file}");
    }
}

/// Everything the server should get is there.
async fn settle(drive: &Drive) {
    tokio::time::timeout(Duration::from_secs(30), drive.finish()).await.expect("in time");
    assert!(drive.report().files.is_empty(), "{:?}", drive.report());
}

async fn exercise(address: &str, secret: &'static str) {
    let ssh = SshSetup { config_file: None, own: None };
    let address = Address::parse(address).unwrap();
    let client = Arc::new(Client::new(&address, ssh, Arc::new(Knows(secret))).unwrap());
    for _ in 0..50 {
        if client.session().connect().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let home = client.start_folder(&address.folder).await.unwrap();
    let folder = home.join(format!("drive-{:08x}", rand::random::<u32>()));
    client.make_folder(&folder).await.unwrap();
    let storage = tempfile::tempdir().unwrap();
    let pace = Pace {
        closed: Duration::from_millis(200),
        empty: Duration::from_millis(300),
        ..Pace::default()
    };
    let drive = Drive::start(client.clone(), folder.clone(), storage.path(), pace, Arc::new(Quiet));
    let drive = drive.await.unwrap();
    let system = System::new(&drive).await;
    let root = &system.root;

    let content = noise(9_000_000);
    let sub = system.make_folder(root, "a folder").await.unwrap();
    let large = system.save(&sub, "large", &content).await;
    system.save(&sub, ".DS_Store", b"x").await;
    system.save(root, "empty", b"").await;
    settle(&drive).await;
    let names = |items: Vec<starport_client::FileItem>| {
        let mut names: Vec<_> = items.into_iter().map(|item| item.name).collect();
        names.sort();
        names
    };
    assert_eq!(names(client.list(&folder).await.unwrap()), ["a folder", "empty"]);
    assert_eq!(names(client.list(&folder.join("a folder")).await.unwrap()), ["large"]);

    // Once more in a part of it, by way of a new drive that knows nothing.
    drop(drive);
    let drive = Drive::start(client.clone(), folder.clone(), storage.path(), pace, Arc::new(Quiet));
    let drive = drive.await.unwrap();
    let system = System::new(&drive).await;
    let root = &system.root;
    assert_eq!(system.attributes(&large).await, Err(STALE), "it was for the other one");
    let large = system.at("a folder/large").await;
    assert!(system.read_all(&large).await == content);
    assert_eq!(system.read(&large, 5_000_000, 9).await.unwrap().0, content[5_000_000..5_000_009]);
    assert_eq!(system.write(&large, 8_999_999, b"end").await, 0);
    system.close(&large).await;
    settle(&drive).await;
    assert_eq!(system.attributes(&large).await.unwrap().size, 9_000_002);

    // While there is something to upload, and after.
    let sub = system.at("a folder").await;
    assert_eq!(system.write(&large, 0, b"start").await, 0);
    system.close(&large).await;
    assert_eq!(system.rename((&sub, "large"), (root, "moved")).await, 0);
    settle(&drive).await;
    assert_eq!(system.write(&large, 5, b"!").await, 0);
    system.close(&large).await;
    settle(&drive).await;
    let mut expected = content.clone();
    expected[..6].copy_from_slice(b"start!");
    expected.truncate(8_999_999);
    expected.extend(b"end");
    let copy = storage.path().join("copy");
    let moved = folder.join("moved");
    starport_core::download(client.session(), &moved, &copy, |_| {}).await.unwrap();
    assert!(std::fs::read(&copy).unwrap() == expected);

    // Saving by replacing.
    system.save(root, "new", b"new").await;
    assert_eq!(system.rename((root, "new"), (root, "moved")).await, 0);
    settle(&drive).await;
    assert_eq!(system.read_all(&system.at("moved").await).await, b"new");
    assert_eq!(system.rename((root, "a folder"), (root, "b")).await, 0);
    assert_eq!(system.list(root).await, ["b", "empty", "moved"]);
    let sub = system.at("b").await;
    assert_eq!(system.remove(&sub, ".DS_Store").await, MISSING, "that one was not kept");
    assert_eq!(system.remove_folder(root, "b").await, 0);
    assert_eq!(system.remove(root, "moved").await, 0);
    assert_eq!(names(client.list(&folder).await.unwrap()), ["empty"]);
    let problems = starport_core::remove_tree(client.session(), &folder, &Tally::default()).await;
    assert!(problems.unwrap().is_empty());
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn vsftpd() {
    exercise("ftp://alice@127.0.0.1:2121", "wonderland").await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn proftpd() {
    exercise("ftp://alice@127.0.0.1:2122", "wonderland").await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn pureftpd() {
    exercise("ftp://alice@127.0.0.1:2123", "wonderland").await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn versitygw() {
    exercise("s3://alice@127.0.0.1:2126/files", "wonderland").await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn garage() {
    let secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    exercise("http://GK0123456789abcdef01234567@127.0.0.1:2127/files", secret).await;
}
