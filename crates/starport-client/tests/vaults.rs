//! What becomes of vaults when they are locked, or when things are moved. This needs no server.

#[allow(dead_code)]
#[path = "../../starport-drive/tests/memory/mod.rs"]
mod memory;
mod nobody;

use std::{path::Path, sync::Arc};

use async_trait::async_trait;
use memory::Server;
use nobody::Nobody;
use starport_client::Client;
use starport_core::{
    Connector, EntryKind, ErrorKind, Expect, Purpose, Remote, RemotePath, Result, Secret, Session,
    Stream, download, upload, vault,
};

/// Links in vaults are files on the server, but nobody makes any where there are none.
struct WithLinks(Server);

#[async_trait]
impl Connector for WithLinks {
    fn supports_symlinks(&self) -> bool {
        true
    }
    async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
        self.0.open(purpose).await
    }
}

fn password() -> Secret {
    Secret::new("wonderland".into())
}

struct Setup {
    server: Server,
    client: Client,
    session: Session,
    folder: RemotePath,
    top: RemotePath,
    local: tempfile::TempDir,
}

impl Setup {
    async fn new() -> Self {
        let server = Server::default();
        let session = Session::new(WithLinks(server.clone()), 2);
        let client = Client::with_session(session.clone(), Arc::new(Nobody));
        let folder = RemotePath::from("/vault");
        session.create_vault(&folder, password()).await.unwrap();
        let (top, local) = (vault::contents_of(&folder), tempfile::tempdir().unwrap());
        Self { server, client, session, folder, top, local }
    }

    fn local(&self) -> impl AsRef<Path> + use<> {
        self.local.path().join("file")
    }

    async fn put(&self, path: &RemotePath, data: &[u8]) {
        std::fs::write(self.local(), data).unwrap();
        upload(&self.session, self.local().as_ref(), path, Expect::Absent, |_| {}).await.unwrap();
    }

    async fn get(&self, path: &RemotePath) -> Vec<u8> {
        let copy = self.local.path().join("copy");
        download(&self.session, path, &copy, |_| {}).await.unwrap();
        std::fs::read(copy).unwrap()
    }

    async fn is_there(&self, path: &RemotePath) -> bool {
        match self.session.stat(path).await {
            Ok(_) => true,
            Err(error) if error.kind == ErrorKind::NotFound => false,
            Err(error) => panic!("{error}"),
        }
    }
}

#[tokio::test]
async fn folders_do_not_get_into_themselves_by_a_link() {
    let setup = Setup::new().await;
    let (session, at) = (&setup.session, |path: &str| setup.top.join(path));
    for folder in ["a", "a/b", "other"] {
        session.make_dir(&at(folder)).await.unwrap();
    }
    setup.put(&at("a/file"), b"still here").await;
    session.symlink(&at("alias"), b"a").await.unwrap();
    session.symlink(&at("deeper"), b"other/../alias/b").await.unwrap();
    let long = "n".repeat(240);
    let before = setup.server.names();
    for target in ["alias/child", "deeper/child", &format!("alias/{long}")] {
        let error = session.rename(&at("a"), &at(target), false).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidInput, "{target}: {error}");
        let error = session.rename_entry(&at("a"), EntryKind::Directory, &at(target), false).await;
        assert_eq!(error.unwrap_err().kind, ErrorKind::InvalidInput, "{target}");
    }
    assert_eq!(setup.server.names(), before);
    assert_eq!(setup.get(&at("a/file")).await, b"still here");

    // Others may go there, and it may go elsewhere by a link.
    session.rename(&at("other"), &at("alias/other"), false).await.unwrap();
    session.rename(&at("a/b"), &at("alias/c"), false).await.unwrap();
    session.symlink(&at("into"), b"a/other").await.unwrap();
    session.make_dir(&at("new")).await.unwrap();
    session.rename(&at("new"), &at("into/new"), false).await.unwrap();
    assert!(setup.is_there(&at("a/other/new")).await && setup.is_there(&at("a/c")).await);
}

#[tokio::test]
async fn streams_end_when_their_vault_is_locked() {
    let setup = Setup::new().await;
    let (path, data) = (setup.top.join("film"), vec![7; 200_000]);
    setup.put(&path, &data).await;
    let open = async || setup.session.stream(&path, 0).await.unwrap().1;
    let fails = async |stream: &mut Stream| {
        let error = stream.read(&mut [0; 10]).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
        assert!(error.to_string().contains("locked"), "{error}");
    };
    let mut stream = open().await;
    // The rest of the first chunk is decrypted already.
    assert_eq!(stream.read(&mut [0; 10]).await.unwrap(), 10);
    // This changes nothing for who is using it.
    assert!(setup.session.unlock(&setup.folder, password()).await.unwrap());
    assert_eq!(stream.read(&mut [0; 10]).await.unwrap(), 10);

    setup.session.lock(&setup.folder);
    fails(&mut stream).await;
    assert!(setup.session.unlock(&setup.folder, password()).await.unwrap());
    fails(&mut stream).await;
    drop(stream);
    assert_eq!(setup.get(&path).await, data);

    let mut stream = open().await;
    setup.session.disconnect().await;
    fails(&mut stream).await;
}

#[tokio::test]
async fn files_leave_a_vault_by_their_new_name_only() {
    let setup = Setup::new().await;
    let private = setup.top.join("private.txt");
    let public = RemotePath::from("/public.txt");
    setup.put(&private, b"secret").await;
    // This has nothing to do with it.
    setup.server.add("/private.txt", "unrelated");
    setup.client.rename(&private, EntryKind::File, &public).await.unwrap();
    assert_eq!(setup.server.content("/public.txt").unwrap(), b"secret");
    assert_eq!(setup.server.content("/private.txt").unwrap(), b"unrelated");
    assert!(!setup.is_there(&private).await);

    // Back in, and by yet another name.
    let back = setup.top.join("back.txt");
    setup.client.rename(&public, EntryKind::File, &back).await.unwrap();
    assert!(!setup.server.has("/public.txt"));
    assert_eq!(setup.get(&back).await, b"secret");

    let taken = RemotePath::from("/private.txt");
    let error = setup.client.rename(&back, EntryKind::File, &taken).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
    assert_eq!(setup.get(&back).await, b"secret");
}

#[tokio::test]
async fn nothing_is_lost_if_the_new_name_is_taken_meanwhile() {
    let setup = Setup::new().await;
    let private = setup.top.join("private.txt");
    setup.put(&private, b"secret").await;
    // After looking whether the name is free, and before the copy gets it.
    setup.server.appears_with_next_file("/public.txt", "theirs");
    let public = RemotePath::from("/public.txt");
    let error = setup.client.rename(&private, EntryKind::File, &public).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
    assert_eq!(setup.server.content("/public.txt").unwrap(), b"theirs");
    assert!(!setup.server.has("/private.txt"));
    assert_eq!(setup.get(&private).await, b"secret");
}

#[tokio::test]
async fn folders_leave_a_vault_by_their_new_name_only() {
    let setup = Setup::new().await;
    let private = setup.top.join("private");
    setup.session.make_dir(&private).await.unwrap();
    setup.put(&private.join("file"), b"secret").await;
    setup.server.add_folder("/private");
    let public = RemotePath::from("/public");
    setup.client.rename(&private, EntryKind::Directory, &public).await.unwrap();
    assert_eq!(setup.server.content("/public/file").unwrap(), b"secret");
    assert!(!setup.server.has("/private/file"));
    assert!(!setup.is_there(&private).await);
}
