//! What happens when several things are done at the same time. The server is made up, so that each
//! of its answers can be held back until something else has happened.

use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use starport_core::{
    Capabilities, Connector, Entry, EntryKind, Error, ErrorKind, Expect, Metadata, Purpose, Remote,
    RemotePath, RemoteReader, RemoteWriter, Result, Session, Staged, Tally,
};
use starport_mirror::{Item, ItemId, Mirror, ROOT};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};

/// Long enough for whatever does not have to wait for anything.
const A_MOMENT: Duration = Duration::from_millis(100);
const TOO_LONG: Duration = Duration::from_secs(20);

#[derive(Clone, Default)]
struct Server(Arc<State>);

#[derive(Default)]
struct State {
    /// Folders have no contents.
    files: Mutex<BTreeMap<String, Option<Vec<u8>>>>,
    holds: Mutex<Vec<(String, mpsc::UnboundedSender<oneshot::Sender<()>>)>>,
}

/// Every time the server gets to one point.
struct Hold(mpsc::UnboundedReceiver<oneshot::Sender<()>>);

impl Hold {
    /// Waits until the server is there. It goes on once the result is used, or dropped.
    async fn reached(&mut self) -> oneshot::Sender<()> {
        timeout(TOO_LONG, self.0.recv()).await.expect("never got there").unwrap()
    }
}

fn missing(path: &RemotePath) -> Error {
    Error::new(ErrorKind::NotFound, format!("{path}: no such file"))
}

fn exists(path: &RemotePath) -> Error {
    Error::new(ErrorKind::AlreadyExists, format!("{path} exists"))
}

fn describe(contents: Option<&Vec<u8>>) -> Metadata {
    match contents {
        // Every version is told apart by its size.
        Some(data) => Metadata { size: Some(data.len() as u64), ..Metadata::new(EntryKind::File) },
        None => Metadata::new(EntryKind::Directory),
    }
}

impl Server {
    fn hold(&self, what: &str) -> Hold {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.0.holds.lock().unwrap().push((what.to_owned(), sender));
        Hold(receiver)
    }

    async fn at(&self, what: String) {
        let hold = {
            let holds = self.0.holds.lock().unwrap();
            holds.iter().find(|(held, _)| *held == what).map(|(_, sender)| sender.clone())
        };
        if let Some(hold) = hold {
            let (go_on, wait) = oneshot::channel();
            if hold.send(go_on).is_ok() {
                let _ = wait.await;
            }
        }
    }

    fn put(&self, path: &str, contents: &str) {
        self.0.files.lock().unwrap().insert(path.into(), Some(contents.into()));
    }

    fn put_folder(&self, path: &str) {
        self.0.files.lock().unwrap().insert(path.into(), None);
    }

    /// All files, with what is in them.
    fn files(&self) -> Vec<(String, String)> {
        let files = self.0.files.lock().unwrap();
        files
            .iter()
            .filter_map(|(path, data)| {
                Some((path.clone(), String::from_utf8(data.clone()?).unwrap()))
            })
            .collect()
    }

    fn get(&self, path: &RemotePath) -> Result<Option<Vec<u8>>> {
        if path.as_bytes() == b"/" {
            return Ok(None);
        }
        let files = self.0.files.lock().unwrap();
        files.get(&path.to_string()).cloned().ok_or_else(|| missing(path))
    }
}

#[async_trait]
impl Connector for Server {
    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl Remote for Server {
    fn capabilities(&self) -> Capabilities {
        Capabilities { stores_whole_files: true, ..Capabilities::default() }
    }

    async fn ping(&mut self) -> Result<()> {
        Ok(())
    }

    async fn home(&mut self) -> Result<RemotePath> {
        Ok("/".into())
    }

    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        self.get(dir)?;
        let entries = {
            let files = self.0.files.lock().unwrap();
            files
                .iter()
                .map(|(path, data)| (RemotePath::from(path.as_str()), data))
                .filter(|(path, _)| path.parent() == *dir)
                .map(|(path, data)| Entry {
                    name: path.file_name().unwrap().to_vec(),
                    metadata: describe(data.as_ref()),
                })
                .collect()
        };
        self.at(format!("listed {dir}")).await;
        Ok(entries)
    }

    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        self.get(path).map(|data| describe(data.as_ref()))
    }

    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        Ok(path.clone())
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        if self.get(path).is_ok() {
            return Err(exists(path));
        }
        self.put_folder(&path.to_string());
        Ok(())
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        self.get(path)?;
        self.0.files.lock().unwrap().remove(&path.to_string());
        Ok(())
    }

    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.remove_file(path).await
    }

    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, _: bool) -> Result<()> {
        self.get(from)?;
        self.get(&to.parent())?;
        if self.get(to).is_ok() {
            return Err(exists(to));
        }
        {
            let mut files = self.0.files.lock().unwrap();
            let (from, to) = (from.to_string(), to.to_string());
            *files = std::mem::take(&mut *files)
                .into_iter()
                .map(|(path, data)| match path.strip_prefix(&from) {
                    Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                        (format!("{to}{rest}"), data)
                    }
                    _ => (path, data),
                })
                .collect();
        }
        self.at(format!("renamed {from}")).await;
        Ok(())
    }

    async fn set_mode(&mut self, _: &RemotePath, _: u32) -> Result<()> {
        Ok(())
    }

    async fn set_owner(&mut self, _: &RemotePath, _: (u32, u32)) -> Result<()> {
        Ok(())
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        self.at(format!("reading {path}")).await;
        let data = self.get(path)?.unwrap();
        Ok(Box::new(Reader(io::Cursor::new(data[offset as usize..].to_vec()))))
    }

    async fn write(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteWriter>> {
        unreachable!("files are stored whole")
    }

    async fn store(
        &mut self,
        path: &RemotePath,
        _: u64,
        expect: Expect,
        _: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteWriter>> {
        Ok(Box::new(Writer { server: self.clone(), path: path.clone(), expect, data: vec![] }))
    }
}

struct Reader(io::Cursor<Vec<u8>>);

impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buffer)
    }
}

#[async_trait]
impl RemoteReader for Reader {
    async fn finish(self: Box<Self>) -> Result<()> {
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::new(ErrorKind::Server, error.to_string())
    }
}

struct Writer {
    server: Server,
    path: RemotePath,
    expect: Expect,
    data: Vec<u8>,
}

impl AsyncWrite for Writer {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.data.extend_from_slice(data);
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[async_trait]
impl RemoteWriter for Writer {
    async fn finish(self: Box<Self>) -> Result<()> {
        let Self { server, path, expect, data } = *self;
        server.at(format!("storing {path}")).await;
        server.get(&path.parent())?;
        let current = server.get(&path).ok().map(|data| describe(data.as_ref()).fingerprint());
        match (expect, current) {
            (Expect::Absent, Some(_)) => return Err(exists(&path)),
            (Expect::Unchanged(base), current) if current != Some(base) => {
                return Err(Error::new(ErrorKind::RemoteChanged, format!("{path} was changed")));
            }
            _ => {}
        }
        server.0.files.lock().unwrap().insert(path.to_string(), Some(data));
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::new(ErrorKind::Server, error.to_string())
    }
}

#[derive(Clone)]
struct Setup {
    server: Server,
    session: Session,
    mirror: Arc<Mirror>,
    local: Arc<tempfile::TempDir>,
}

impl Setup {
    fn new() -> Self {
        let server = Server::default();
        let local = tempfile::tempdir().unwrap();
        let mirror = Mirror::open(&local.path().join("mirror"), "test", "/").unwrap();
        Self {
            session: Session::new(server.clone(), 4),
            server,
            mirror: Arc::new(mirror),
            local: Arc::new(local),
        }
    }

    /// Does something in the background.
    fn start<T: Send + 'static, F: Future<Output = T> + Send + 'static>(
        &self,
        work: impl FnOnce(Self) -> F,
    ) -> JoinHandle<T> {
        tokio::spawn(work(self.clone()))
    }

    fn write_local(&self, contents: &str) -> PathBuf {
        let path = self.local.path().join(format!("local {contents}"));
        std::fs::write(&path, contents).unwrap();
        path
    }

    async fn refresh(&self, folder: ItemId) {
        self.mirror.refresh(&self.session, folder).await.unwrap();
    }

    fn find(&self, folder: ItemId, name: &str) -> Option<Item> {
        let children = self.mirror.children(folder).unwrap().unwrap();
        children.into_iter().find(|item| item.name == name.as_bytes())
    }

    async fn create(&self, folder: ItemId, name: &str, contents: &str) -> Result<Item> {
        let local = self.write_local(contents);
        let tally = Tally::default();
        self.mirror.create(&self.session, folder, name.as_bytes(), &local, &tally).await
    }

    async fn update(&self, item: &Item, contents: &str) -> Result<Item> {
        let (local, tally) = (self.write_local(contents), Tally::default());
        let updated =
            self.mirror.update(&self.session, item.id, &local, &item.version, None, &tally).await?;
        assert_eq!(updated.kept_as, None);
        Ok(updated.item)
    }

    async fn rename(&self, id: ItemId, folder: ItemId, name: &str) -> Result<Item> {
        self.mirror.rename(&self.session, id, folder, name.as_bytes()).await
    }

    async fn remove(&self, item: &Item) -> Result<()> {
        let base = (!item.is_folder).then_some(item.version.as_str());
        self.mirror.remove(&self.session, item.id, base, true, &Tally::default()).await
    }
}

async fn done<T>(task: JoinHandle<T>) -> T {
    timeout(TOO_LONG, task).await.expect("never finishes").unwrap()
}

fn files(files: &[(String, String)]) -> Vec<(&str, &str)> {
    files.iter().map(|(path, contents)| (path.as_str(), contents.as_str())).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listing_leaves_alone_what_was_changed_since_it_began() {
    let setup = Setup::new();
    setup.server.put("/changed", "old");
    setup.server.put("/removed", "old");
    setup.server.put("/theirs", "old");
    setup.refresh(ROOT).await;
    let changed = setup.find(ROOT, "changed").unwrap();
    let removed = setup.find(ROOT, "removed").unwrap();
    let theirs = setup.find(ROOT, "theirs").unwrap();
    setup.server.0.files.lock().unwrap().remove("/theirs");
    setup.server.put("/news", "news");
    let anchor = setup.mirror.anchor().unwrap();

    let mut hold = setup.server.hold("listed /");
    let mut refresh = setup.start(async |setup| setup.refresh(ROOT).await);
    let mut created = vec![];
    let mut updated = None;
    // Something happens during every listing, however often it is tried.
    loop {
        let go_on = tokio::select! {
            go_on = hold.reached() => go_on,
            result = &mut refresh => break result.unwrap(),
        };
        if created.is_empty() {
            updated = Some(setup.update(&changed, "newer").await.unwrap());
            setup.remove(&removed).await.unwrap();
        }
        let name = format!("new {}", created.len());
        created.push(setup.create(ROOT, &name, "new").await.unwrap());
        created.push(
            setup
                .mirror
                .make_folder(&setup.session, ROOT, format!("folder {name}").as_bytes())
                .await
                .unwrap(),
        );
        go_on.send(()).unwrap();
    }

    for item in &created {
        assert_eq!(&setup.mirror.item(item.id).unwrap(), item);
    }
    assert_eq!(setup.mirror.item(changed.id).unwrap(), updated.unwrap());
    assert!(setup.find(ROOT, "removed").is_none());
    // Everything else is as listed.
    assert!(setup.find(ROOT, "news").is_some());
    let changes = setup.mirror.changes(anchor).unwrap().unwrap();
    let mut gone = changes.gone;
    gone.sort_unstable();
    assert_eq!(gone, [removed.id, theirs.id]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_not_renamed_while_it_is_saved() {
    let setup = Setup::new();
    setup.server.put("/old name", "old");
    setup.refresh(ROOT).await;
    let item = setup.find(ROOT, "old name").unwrap();

    let mut hold = setup.server.hold("storing /old name");
    let update = {
        let item = item.clone();
        setup.start(async move |setup| setup.update(&item, "newer").await)
    };
    let go_on = hold.reached().await;
    let rename = setup.start(async move |setup| setup.rename(item.id, ROOT, "new name").await);
    sleep(A_MOMENT).await;
    drop(go_on);
    drop(hold);

    let updated = done(update).await.unwrap();
    let renamed = done(rename).await.unwrap();
    assert_eq!((updated.id, renamed.id), (item.id, item.id));
    assert_eq!(renamed.version, updated.version);
    assert_eq!(files(&setup.server.files()), [("/new name", "newer")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_is_not_renamed_while_something_is_stored_in_it() {
    let setup = Setup::new();
    setup.server.put_folder("/a");
    setup.refresh(ROOT).await;
    let a = setup.find(ROOT, "a").unwrap();

    let mut hold = setup.server.hold("storing /a/new");
    let create = setup.start(async move |setup| setup.create(a.id, "new", "new").await);
    let go_on = hold.reached().await;
    let rename = setup.start(async move |setup| setup.rename(a.id, ROOT, "b").await);
    sleep(A_MOMENT).await;
    drop(go_on);
    drop(hold);

    let created = done(create).await.unwrap();
    assert_eq!(done(rename).await.unwrap().id, a.id);
    assert_eq!(files(&setup.server.files()), [("/b/new", "new")]);
    assert_eq!(setup.mirror.item(created.id).unwrap().parent, a.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_being_renamed_is_deleted_under_its_new_name() {
    let setup = Setup::new();
    setup.server.put("/old name", "old");
    setup.refresh(ROOT).await;
    let item = setup.find(ROOT, "old name").unwrap();

    let mut hold = setup.server.hold("renamed /old name");
    let rename = setup.start(async move |setup| setup.rename(item.id, ROOT, "new name").await);
    let go_on = hold.reached().await;
    let remove = {
        let item = item.clone();
        setup.start(async move |setup| setup.remove(&item).await)
    };
    // This is about another file, although the mirror still knows the first one by that name.
    let create = setup.start(async |setup| setup.create(ROOT, "old name", "other").await);
    sleep(A_MOMENT).await;
    drop(go_on);

    done(rename).await.unwrap();
    done(remove).await.unwrap();
    let created = done(create).await.unwrap();
    assert_ne!(created.id, item.id);
    assert_eq!(files(&setup.server.files()), [("/old name", "other")]);
    assert_eq!(setup.mirror.item(item.id).unwrap_err().kind, ErrorKind::NotFound);
}

/// Downloads can take long, and most servers do not mind. So nobody waits for them.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_renamed_during_a_download_is_found_again() {
    let setup = Setup::new();
    setup.server.put_folder("/a");
    setup.server.put("/a/file", "contents");
    setup.refresh(ROOT).await;
    let a = setup.find(ROOT, "a").unwrap();
    setup.refresh(a.id).await;
    let file = setup.find(a.id, "file").unwrap();

    let mut hold = setup.server.hold("reading /a/file");
    let target = setup.local.path().join("fetched");
    let fetch = {
        let target = target.clone();
        setup.start(async move |setup| {
            setup.mirror.fetch(&setup.session, file.id, &target, &Tally::default()).await
        })
    };
    let go_on = hold.reached().await;
    timeout(TOO_LONG, setup.rename(a.id, ROOT, "b")).await.expect("has to wait").unwrap();
    // By the time the server gets to it, there is something else.
    setup.server.put_folder("/a");
    setup.server.put("/a/file", "not this");
    drop(go_on);

    assert_eq!(done(fetch).await.unwrap().id, file.id);
    assert_eq!(std::fs::read_to_string(target).unwrap(), "contents");
    assert_eq!(setup.mirror.item(file.id).unwrap().parent, a.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_file_is_only_forgotten_if_it_was_looked_for_in_the_right_place() {
    let setup = Setup::new();
    setup.server.put("/old name", "contents");
    setup.server.put("/missing", "contents");
    setup.refresh(ROOT).await;
    let file = setup.find(ROOT, "old name").unwrap();
    let missing = setup.find(ROOT, "missing").unwrap();
    setup.server.0.files.lock().unwrap().remove("/missing");

    // The server has renamed it, but the mirror has not heard of that yet.
    let mut hold = setup.server.hold("renamed /old name");
    let rename = setup.start(async move |setup| setup.rename(file.id, ROOT, "new name").await);
    let go_on = hold.reached().await;
    let fetch = |id: ItemId| {
        setup.start(async move |setup| {
            let target = setup.local.path().join(format!("fetched {id}"));
            setup.mirror.fetch(&setup.session, id, &target, &Tally::default()).await
        })
    };
    let (fetch_file, fetch_missing) = (fetch(file.id), fetch(missing.id));
    assert_eq!(done(fetch_missing).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(setup.mirror.item(missing.id).unwrap_err().kind, ErrorKind::NotFound);
    sleep(A_MOMENT).await;
    drop(go_on);

    done(rename).await.unwrap();
    assert_eq!(done(fetch_file).await.unwrap().name, b"new name");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_upload_only_holds_up_what_it_has_to() {
    let setup = Setup::new();
    setup.server.put_folder("/a");
    setup.server.put_folder("/b");
    setup.server.put("/a/other", "other");
    setup.refresh(ROOT).await;
    let (a, b) = (setup.find(ROOT, "a").unwrap(), setup.find(ROOT, "b").unwrap());
    setup.refresh(a.id).await;
    let other = setup.find(a.id, "other").unwrap();

    let mut hold = setup.server.hold("storing /a/big");
    let create = setup.start(async move |setup| setup.create(a.id, "big", "big").await);
    let _go_on = hold.reached().await;
    let rename_a = setup.start(async move |setup| setup.rename(a.id, ROOT, "c").await);
    sleep(A_MOMENT).await;
    timeout(TOO_LONG, async {
        setup.rename(other.id, b.id, "moved").await.unwrap();
        setup.rename(b.id, ROOT, "d").await.unwrap();
        for folder in [ROOT, a.id, b.id] {
            setup.refresh(folder).await;
        }
        setup.create(b.id, "small", "small").await.unwrap();
    })
    .await
    .expect("has to wait");
    assert!(!rename_a.is_finished());

    // Cancelled, so nothing is in the way anymore.
    create.abort();
    assert_eq!(done(rename_a).await.unwrap().name, b"c");
    assert_eq!(files(&setup.server.files()), [("/d/moved", "other"), ("/d/small", "small")]);
}
