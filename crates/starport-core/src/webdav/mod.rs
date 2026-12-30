//! WebDAV: files on web servers, as Nextcloud, many storage boxes at home, and Apache offer them.
//!
//! Servers differ in how much of the protocol they get right. What only some of them do, such as
//! checking conditions, is made use of but never relied on.

mod http;
mod upload;
mod xml;

use std::sync::Arc;

use async_trait::async_trait;
use hyper::{
    Method, StatusCode,
    header::{CONTENT_RANGE, LAST_MODIFIED},
};
use tokio::sync::Mutex;

use crate::{
    Capabilities, Connector, Entry, Error, ErrorKind, Expect, Interaction, Metadata, Purpose,
    Remote, RemotePath, RemoteReader, RemoteWriter, Result, Secret, Space, Staged,
    http::{Reader, Refusal, date},
    password,
    route::Route,
};
use http::{Client, Login, Request, Shared, absolute, explain};
use starport_text::text;
use upload::Attempt;
use xml::Item;

const PASSWORD_TRIES: usize = 3;
/// Nextcloud and ownCloud have the files of whoever logs in here. People know the address of their
/// server, but rarely this.
const CLOUD: &str = "/remote.php/webdav";

#[derive(Debug, Clone)]
pub struct WebdavTarget {
    pub host: String,
    pub port: Option<u16>,
    /// Without one, only what is open to everyone can be seen.
    pub user: Option<String>,
    /// Where on the server the files are, as in its web address. Everything else there may be
    /// something other than files. If this is empty, the likely places are tried.
    pub folder: String,
    /// Without encryption, files are readable by anyone on the network. So is the password, unless
    /// the server supports a login that does not reveal it.
    pub encrypted: bool,
}

pub struct WebdavConnector {
    shared: Arc<Shared>,
    interaction: Arc<dyn Interaction>,
    /// Kept before it is known to be right, so that a failure to connect does not mean asking again.
    password: Mutex<Option<Secret>>,
    /// The first path the session intends to touch, before login has happened.
    headed: std::sync::Mutex<Option<RemotePath>>,
}

impl WebdavConnector {
    pub fn new(target: WebdavTarget, interaction: Arc<dyn Interaction>) -> Result<Self> {
        Self::through(Route::default(), target, interaction)
    }

    pub fn through(
        route: Route,
        target: WebdavTarget,
        interaction: Arc<dyn Interaction>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared::new(target, route)?);
        Ok(Self {
            shared,
            interaction,
            password: Mutex::default(),
            headed: std::sync::Mutex::default(),
        })
    }

    /// Finds out where the files are, and how to get at them. Returns what the login probe learned
    /// about its target path, if anything, so an immediate lookup on this lease need not repeat it.
    async fn log_in(
        &self,
        client: &mut Client,
        password: &mut Option<Secret>,
    ) -> Result<Option<(RemotePath, Option<Item>)>> {
        // First without a password, as servers then say in which way they want it. And if this is
        // no WebDAV server at all, nobody should have to enter one to find out.
        let (folder, probe, is_open, found) = self.find_files(client).await?;
        let target = &self.shared.target;
        let refused = |message: String| Err(Error::new(ErrorKind::AuthenticationFailed, message));
        let Some(user) = &target.user else {
            if !is_open {
                return refused(text!("{host} wants a user name and password", host = target.host));
            }
            let _ = self.shared.home.set(folder);
            return Ok(found.map(|item| (probe, item)));
        };
        for attempt in 0..PASSWORD_TRIES {
            let value = match &*password {
                Some(value) => value.clone(),
                None => {
                    let (port, retry) = (self.shared.endpoint.port(), attempt > 0);
                    password::ask(&*self.interaction, user, &target.host, port, retry).await?
                }
            };
            *password = Some(value.clone());
            client.login = Some(Login { user: user.clone(), password: value });
            match client.look(&probe).await {
                Err(refusal) if refusal.error.kind == ErrorKind::AuthenticationFailed => {}
                Ok(found) => {
                    let _ = self.shared.home.set(folder);
                    return Ok(Some((probe, found)));
                }
                // It knows who we are, or would have asked again. The folder is another matter.
                Err(Refusal { status: Some(StatusCode::FORBIDDEN), .. }) => {
                    let _ = self.shared.home.set(folder);
                    return Ok(None);
                }
                // If the server rejected the specific child path (for example, an invalid name),
                // verify login against the configured folder instead so the real error surfaces
                // during the operation itself.
                Err(refusal) if probe != folder && !refusal.error.is_transient() => {
                    match client.look(&folder).await {
                        Err(refusal) if refusal.error.kind == ErrorKind::AuthenticationFailed => {}
                        Ok(_) | Err(Refusal { status: Some(StatusCode::FORBIDDEN), .. }) => {
                            let _ = self.shared.home.set(folder);
                            return Ok(None);
                        }
                        Err(refusal) => return Err(refusal.error),
                    }
                }
                Err(refusal) => return Err(refusal.error),
            }
            *password = None;
        }
        refused(text!("{host} didn't accept the password for {user}", host = target.host))
    }

    /// Also says whether they can be seen without logging in, and what the probe found when it did.
    async fn find_files(
        &self,
        client: &mut Client,
    ) -> Result<(RemotePath, RemotePath, bool, Option<Option<Item>>)> {
        let target = &self.shared.target;
        let is_known = !target.folder.trim_matches('/').is_empty();
        let folder = absolute(&RemotePath::new(target.folder.as_str()));
        let probe = if is_known {
            self.headed.lock().unwrap().clone().unwrap_or_else(|| folder.clone())
        } else {
            folder.clone()
        };
        let mut probed = client.look(&probe).await;
        // If probing a specific child path returned a missing/rejected status, fall back to the
        // configured folder so we neither miss a Digest challenge on a server that checks
        // existence before auth nor mistake a rejected filename for a non-WebDAV server.
        let fell_back = probe != folder
            && match &probed {
                Ok(None) => target.user.is_some(),
                Err(refusal) => {
                    !matches!(
                        refusal.status,
                        Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
                    ) && !refusal.error.is_transient()
                }
                Ok(Some(_)) => false,
            };
        let probe = if fell_back {
            probed = client.look(&folder).await;
            folder.clone()
        } else {
            probe
        };
        let error = match probed {
            Err(refusal) if refusal.status == Some(StatusCode::UNAUTHORIZED) => {
                return Ok((folder, probe, false, None));
            }
            // Whatever there is to say about the folder will be said once it is opened.
            Ok(Some(item)) => return Ok((folder, probe, true, Some(Some(item)))),
            Err(Refusal { status: Some(StatusCode::FORBIDDEN), .. }) => {
                return Ok((folder, probe, true, None));
            }
            Ok(None) if is_known => return Ok((folder, probe, true, Some(None))),
            Ok(None) => Error::new(ErrorKind::NotFound, text!("there is nothing at the top")),
            Err(refusal) if refusal.error.is_transient() => return Err(refusal.error),
            Err(refusal) => refusal.error,
        };
        if !is_known {
            let cloud: RemotePath = CLOUD.into();
            match client.look(&cloud).await {
                Ok(Some(item)) => return Ok((cloud.clone(), cloud, true, Some(Some(item)))),
                Err(refusal) if refusal.status == Some(StatusCode::UNAUTHORIZED) => {
                    return Ok((cloud.clone(), cloud, false, None));
                }
                Err(refusal) if refusal.error.is_transient() => return Err(refusal.error),
                _ => {}
            }
        }
        let host = &target.host;
        let advice = match (is_known, target.encrypted) {
            (_, false) => text!("Check the folder, and whether the server only supports HTTPS"),
            (true, true) => text!("Check the folder"),
            (false, true) => {
                text!("Enter the folder that is part of its WebDAV address, such as “/webdav”")
            }
        };
        Err(Error::new(
            ErrorKind::Unsupported,
            text!("{host} does not offer WebDAV at {folder} ({error}). {advice}"),
        ))
    }
}

#[async_trait]
impl Connector for WebdavConnector {
    fn suspect(&self) {
        self.shared.endpoint.route.suspect();
    }

    async fn disconnect(&self) {
        self.shared.endpoint.route.release().await;
    }

    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        if self.shared.login.get().is_none() {
            // Held throughout so that two connections never ask the same thing at once.
            let mut password = self.password.lock().await;
            if self.shared.login.get().is_none() {
                let mut client = Client::new(self.shared.clone());
                client.line.introduce(&self.shared.target.host, &*self.interaction).await?;
                let initial_seen = self.log_in(&mut client, &mut password).await?;
                let _ = self.shared.login.set(client.login.clone());
                return Ok(Box::new(WebdavRemote::with_initial(client, initial_seen)));
            }
        }
        let mut client = Client::new(self.shared.clone());
        client.line.introduce(&self.shared.target.host, &*self.interaction).await?;
        Ok(Box::new(WebdavRemote::new(client)))
    }

    fn head_for(&self, path: &RemotePath) {
        if self.shared.login.get().is_none() {
            *self.headed.lock().unwrap() = Some(absolute(path));
        }
    }

    fn shares_idle(&self) -> bool {
        true
    }
}

struct WebdavRemote {
    /// Shared only with the writer, which needs it for as long as it is there.
    client: Arc<Mutex<Client>>,
    /// The last thing that was looked at, or the absence of one. Whoever goes on to read or replace
    /// it means just this version.
    seen: Option<(RemotePath, Option<Item>)>,
    /// What [`WebdavConnector::log_in`] just looked at when opening this connection. Consumed at
    /// most once by the first lookup on the same lease, and cleared when released to the pool.
    initial_seen: Option<(RemotePath, Option<Item>)>,
}

impl WebdavRemote {
    fn new(client: Client) -> Self {
        Self::with_initial(client, None)
    }

    fn with_initial(client: Client, initial_seen: Option<(RemotePath, Option<Item>)>) -> Self {
        Self { client: Arc::new(Mutex::new(client)), seen: None, initial_seen }
    }

    async fn look(&mut self, path: &RemotePath) -> Result<Option<Item>> {
        self.seen = None;
        let path = absolute(path);
        let found = match self.initial_seen.take() {
            Some((seen, item)) if seen == path => item,
            _ => self.client.lock().await.look(&path).await?,
        };
        self.seen = Some((path, found.clone()));
        Ok(found)
    }

    /// Like [`look`](Self::look), unless that is what was done last.
    async fn recall(&mut self, path: &RemotePath) -> Result<Option<Item>> {
        self.initial_seen = None;
        let path = absolute(path);
        match self.seen.take() {
            Some((seen, item)) if seen == path => Ok(item),
            _ => Ok(self.client.lock().await.look(&path).await?),
        }
    }
}

#[async_trait]
impl Remote for WebdavRemote {
    fn capabilities(&self) -> Capabilities {
        Capabilities { stores_whole_files: true, ..Default::default() }
    }

    async fn ping(&mut self) -> Result<()> {
        self.initial_seen = None;
        let mut client = self.client.lock().await;
        let host = client.shared.target.host.clone();
        client.line.ping(&host).await
    }

    fn reset_cached(&mut self) {
        self.seen = None;
        self.initial_seen = None;
    }

    async fn home(&mut self) -> Result<RemotePath> {
        // Folders are entered as they are in the web address, so they start at the top.
        let client = self.client.lock().await;
        let is_entered = !client.shared.target.folder.trim_matches('/').is_empty();
        let home = client.shared.home.get().filter(|_| !is_entered);
        Ok(home.cloned().unwrap_or_else(|| "/".into()))
    }

    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        self.initial_seen = None;
        self.client.lock().await.contents(dir).await
    }

    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        self.look(path).await?.map(|item| item.metadata).ok_or_else(|| Error::not_found(path))
    }

    /// Servers follow links by themselves, and do not tell.
    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        Ok(path.clone())
    }

    async fn space(&mut self, folder: &RemotePath) -> Result<Option<Space>> {
        self.initial_seen = None;
        self.client.lock().await.space(folder).await
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        // Some servers say that they have made it even if it was there before.
        if self.look(path).await?.is_some() {
            return Err(Error::already_exists(path));
        }
        self.seen = None;
        let mut client = self.client.lock().await;
        let Err(refusal) = client.call(&Request::special("MKCOL", path).folder()).await else {
            return Ok(());
        };
        // Said in many ways, some of which mean other things as well.
        if refusal.status.is_some()
            && !refusal.error.is_transient()
            && matches!(client.look(path).await, Ok(Some(_)))
        {
            return Err(Error::already_exists(path));
        }
        Err(refusal.error)
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        self.seen = None;
        self.initial_seen = None;
        self.client.lock().await.call(&Request::new(Method::DELETE, path).patient()).await?;
        Ok(())
    }

    /// Servers delete folders with everything in them, so this has to look first.
    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.check_removable(path).await?;
        self.seen = None;
        self.initial_seen = None;
        let mut client = self.client.lock().await;
        let listing = client.listing(path).await?;
        if listing.folder.as_ref().is_some_and(|found| !found.is_folder()) {
            return Err(Error::new(ErrorKind::InvalidInput, text!("{path} is not a folder")));
        }
        if !listing.entries.is_empty() || listing.has_other {
            return Err(Error::not_empty(path));
        }
        if let Some((status, failed_path)) = listing.failures.into_iter().next() {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::MULTI_STATUS);
            return Err(explain(&String::from_utf8_lossy(&failed_path), status, None).error);
        }
        if listing.folder.is_none() {
            return Err(Error::new(
                ErrorKind::Server,
                text!("{path}: couldn't check whether the folder is empty"),
            ));
        }
        client.call(&Request::new(Method::DELETE, path).folder().patient()).await?;
        Ok(())
    }

    async fn check_removable(&mut self, path: &RemotePath) -> Result<()> {
        let path = absolute(path);
        if path.as_bytes() == b"/" || path == self.home().await? {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("the top folder cannot be deleted"),
            ));
        }
        Ok(())
    }

    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        let is_folder = self.look(from).await?.ok_or_else(|| Error::not_found(from))?.is_folder();
        self.seen = None;
        if is_folder && from != to && to.is_inside(from) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                text!("{from} cannot be moved into itself"),
            ));
        }
        let mut client = self.client.lock().await;
        // Servers would replace a folder with everything in it.
        if replace && client.look(to).await?.is_some_and(|there| is_folder || there.is_folder()) {
            return Err(Error::already_exists(to));
        }
        client.rename(from, to, is_folder, replace && !is_folder).await?;
        Ok(())
    }

    async fn set_mode(&mut self, path: &RemotePath, _: u32) -> Result<()> {
        Err(Error::new(ErrorKind::Unsupported, text!("{path}: WebDAV has no such permissions")))
    }

    async fn set_owner(&mut self, path: &RemotePath, _: (u32, u32)) -> Result<()> {
        Err(Error::new(ErrorKind::Unsupported, text!("{path}: WebDAV cannot change owners")))
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        self.read_sized(path, offset, None).await
    }

    async fn read_sized(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: Option<u64>,
    ) -> Result<Box<dyn RemoteReader>> {
        self.initial_seen = None;
        let abs = absolute(path);
        let seen = self.seen.take().filter(|(seen, _)| *seen == abs).and_then(|(_, item)| item);
        // Servers refuse to send nothing.
        if offset > 0 && size == Some(offset) {
            return Ok(Box::new(Reader::new(path, None, 0)));
        }
        // Files are wanted as they are. Without this, some would be compressed on the way.
        let mut request = Request::new(Method::GET, path).header("accept-encoding", "identity");
        if offset > 0 {
            request = request.header("range", format!("bytes={offset}-"));
        }
        let (head, body) = self.client.lock().await.fetch(&request).await?.into_parts();
        if head
            .headers
            .get_all(hyper::header::CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
        {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("{path}: unexpected content encoding"),
            ));
        }
        // Between looking at it and opening it. Looking again helps. This goes by the time, because
        // not every server uses the same tags here as in listings.
        let modified = head.headers.get(LAST_MODIFIED).and_then(|time| date(time.to_str().ok()?));
        if offset > 0
            && let (Some(now), Some(seen)) =
                (modified, seen.and_then(|item| item.metadata.modified))
            && now != seen
        {
            return Err(Error::lost(text!("{path} was changed just now")));
        }
        // Not every server can start in the middle. That costs time, but not the download.
        let skip = match head.status {
            StatusCode::PARTIAL_CONTENT => {
                let range = head
                    .headers
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(content_range);
                let is_expected = range.is_some_and(|range| {
                    range.start == offset
                        && size.is_none_or(|known| {
                            range.total.is_none_or(|total| total == known) && range.end < known
                        })
                });
                if !is_expected {
                    return Err(Error::new(
                        ErrorKind::Server,
                        text!("{path}: the server sent an unexpected byte range"),
                    ));
                }
                0
            }
            StatusCode::OK => offset,
            status => {
                return Err(Error::new(
                    ErrorKind::Server,
                    text!("{path}: the server answered “{status}”"),
                ));
            }
        };
        Ok(Box::new(Reader::new(path, Some(body), skip)))
    }

    async fn write(&mut self, path: &RemotePath, _: u64) -> Result<Box<dyn RemoteWriter>> {
        let message = text!("{path}: WebDAV can only store whole files");
        Err(Error::new(ErrorKind::Unsupported, message))
    }

    async fn store(
        &mut self,
        path: &RemotePath,
        size: u64,
        expect: Expect,
        staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteWriter>> {
        let original = self.recall(path).await?;
        let attempt = match staged.clone().and_then(|staged| staged.downcast::<Attempt>().ok()) {
            Some(attempt) => attempt,
            None => {
                let shared = self.client.lock().await.shared.clone();
                let attempt = Arc::new(Attempt::new(shared, path));
                *staged = Some(attempt.clone());
                attempt
            }
        };
        let client = self.client.clone().lock_owned().await;
        Ok(Box::new(upload::open(client, path, size, expect, original, attempt)?))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ByteRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn content_range(header: &str) -> Option<ByteRange> {
    let (unit, spec) = header.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = spec.trim().split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end) = (start.parse().ok()?, end.parse().ok()?);
    if start > end {
        return None;
    }
    let total = match total {
        "*" => None,
        total => {
            let total = total.parse().ok()?;
            if end >= total {
                return None;
            }
            Some(total)
        }
    };
    Some(ByteRange { start, end, total })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_start_at_the_top() {
        for (path, expected) in
            [("", "/"), ("/", "/"), ("dav", "/dav"), ("./dav", "/dav"), ("/dav/", "/dav")]
        {
            assert_eq!(absolute(&RemotePath::new(path)), expected.into(), "{path}");
        }
    }

    #[test]
    fn content_ranges_are_parsed() {
        assert_eq!(
            content_range("bytes 3-5/6"),
            Some(ByteRange { start: 3, end: 5, total: Some(6) })
        );
        assert_eq!(content_range("Bytes 0-0/*"), Some(ByteRange { start: 0, end: 0, total: None }));
        for bad in ["", "items 0-2/6", "bytes */6", "bytes 4-2/6", "bytes 0-6/6", "bytes 0-2/"] {
            assert_eq!(content_range(bad), None, "{bad}");
        }
    }
}
