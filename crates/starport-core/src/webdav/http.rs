//! Talks to the server: requests with a login, and errors in plain words.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

use data_encoding::BASE64;
use digest_auth::{AuthContext, HttpMethod, Qop, WwwAuthenticateHeader};
use hyper::{
    HeaderMap, Method, Response, StatusCode, Uri,
    body::{Bytes, Incoming},
    header::{
        AUTHORIZATION, CONTENT_LENGTH, COOKIE, HOST, HeaderName, HeaderValue, LOCATION, SET_COOKIE,
        USER_AGENT, WWW_AUTHENTICATE,
    },
};
use starport_text::{localize, text, text_later};

use super::{
    WebdavTarget,
    xml::{self, Item, Part},
};
use crate::{
    Entry, Error, ErrorKind, RemotePath, Result, Secret, Space,
    error::deadline,
    http::{
        Endpoint, Feed, Line, PAUSES, Payload, REPLY, Refusal, Source, USER, Unanswered, encode,
        read_all,
    },
    route::Route,
};

/// Moving may mean copying, and deleting may mean moving to a wastebasket. All of it takes longer the
/// more there is, and nothing is said until it is done.
pub const WORKING: Duration = Duration::from_secs(300);

/// Paths are those of the server's web addresses, so ones without a slash in front start at the top as
/// well.
pub fn absolute(path: &RemotePath) -> RemotePath {
    match path.as_bytes() {
        [b'/', ..] => path.clone(),
        b"." => "/".into(),
        [b'.', b'/', rest @ ..] | rest => RemotePath::from("/").join(rest),
    }
}

#[derive(Clone)]
pub struct Request {
    pub method: Method,
    pub path: RemotePath,
    /// Some servers insist that folders end with a slash.
    pub is_folder: bool,
    pub headers: HeaderMap,
    pub contents: Bytes,
    /// How long the server may take to begin its answer, and to go on with it.
    pub patience: Duration,
}

impl Request {
    pub fn new(method: Method, path: &RemotePath) -> Self {
        let path = absolute(path);
        Self {
            method,
            is_folder: path.as_bytes() == b"/",
            path,
            headers: HeaderMap::new(),
            contents: Bytes::new(),
            patience: REPLY,
        }
    }

    /// One of the methods that only WebDAV has.
    pub fn special(method: &'static str, path: &RemotePath) -> Self {
        Self::new(Method::from_bytes(method.as_bytes()).expect("a valid name"), path)
    }

    pub fn folder(mut self) -> Self {
        self.is_folder = true;
        self
    }

    pub fn patient(mut self) -> Self {
        self.patience = WORKING;
        self
    }

    pub fn header(mut self, name: &'static str, value: impl AsRef<[u8]>) -> Self {
        // All of them are lowercase names, and values that a server gave us or that are ASCII.
        if let Ok(value) = HeaderValue::from_bytes(value.as_ref()) {
            self.headers.insert(HeaderName::from_static(name), value);
        }
        self
    }

    fn address(&self) -> String {
        address(&self.path, self.is_folder)
    }

    /// Whether doing it twice makes no difference.
    fn is_harmless(&self) -> bool {
        matches!(self.method, Method::GET | Method::HEAD) || self.method.as_str() == "PROPFIND"
    }
}

fn address(path: &RemotePath, is_folder: bool) -> String {
    let mut address = encode(absolute(path).as_bytes(), true);
    if is_folder && !address.ends_with('/') {
        address.push('/');
    }
    address
}

#[derive(Clone)]
pub struct Login {
    pub user: String,
    pub password: Secret,
}

/// What all connections to a server have in common.
pub struct Shared {
    pub target: WebdavTarget,
    pub endpoint: Arc<Endpoint>,
    /// Set once the server has let us in, `None` if that was without any.
    pub login: OnceLock<Option<Login>>,
    /// Where files are, if the address did not say.
    pub home: OnceLock<RemotePath>,
    /// The server lets us prove that we know the password, so the password itself is never sent.
    wants_proof: AtomicBool,
    accepts_basic: AtomicBool,
    /// Changes cannot be made to depend on what is there.
    pub lacks_conditions: AtomicBool,
    /// It does not recognize its own name, as happens behind a proxy that takes care of encryption.
    pub wants_bare_destinations: AtomicBool,
    /// New files cannot be stored by another name first.
    pub refuses_temporary: AtomicBool,
}

impl Shared {
    pub fn new(target: WebdavTarget, route: Route) -> Result<Self> {
        let endpoint = Arc::new(Endpoint::new("WebDAV", target.port, target.encrypted, route)?);
        Ok(Self {
            target,
            endpoint,
            login: OnceLock::new(),
            home: OnceLock::new(),
            wants_proof: AtomicBool::new(false),
            accepts_basic: AtomicBool::new(false),
            lacks_conditions: AtomicBool::new(false),
            wants_bare_destinations: AtomicBool::new(false),
            refuses_temporary: AtomicBool::new(false),
        })
    }
}

/// Reads an offer to prove that one knows the password, among others that may come with it.
fn challenge(offer: &str) -> Option<WwwAuthenticateHeader> {
    let start = offer.to_ascii_lowercase().find("digest ")?;
    let mut challenge = digest_auth::parse(&offer[start + "digest ".len()..]).ok()?;
    // The other way includes a hash of the contents, but we want to send files as we read them.
    if let Some(ways) = &mut challenge.qop
        && ways.contains(&Qop::AUTH)
    {
        *ways = vec![Qop::AUTH];
    }
    Some(challenge)
}

/// One connection, replaced as needed.
pub struct Client {
    pub shared: Arc<Shared>,
    pub login: Option<Login>,
    pub line: Line,
    /// What the server last wanted a proof for. Proofs are numbered, and some servers insist on
    /// getting them in order, which only works out if no other connection uses the same.
    challenge: Option<WwwAuthenticateHeader>,
    cookies: Cookies,
}

/// Nextcloud and others recognize us by these. Without, they check the password every time, which
/// they make slow on purpose. Each connection has its own, as servers may not answer two requests of
/// the same visitor at once.
#[derive(Default)]
struct Cookies(BTreeMap<String, String>);

impl Cookies {
    const MOST: usize = 50;

    /// They only ever go back to the server that they came from, so nothing else about them matters.
    fn take(&mut self, headers: &HeaderMap) {
        for cookie in headers.get_all(SET_COOKIE).iter().filter_map(|cookie| cookie.to_str().ok()) {
            let mut parts = cookie.split(';').map(str::trim);
            let Some((name, value)) = parts.next().and_then(|pair| pair.split_once('=')) else {
                continue;
            };
            let is_over = value == "deleted" || parts.any(|p| p.eq_ignore_ascii_case("max-age=0"));
            if is_over || value.is_empty() {
                self.0.remove(name);
            } else if self.0.len() < Self::MOST || self.0.contains_key(name) {
                self.0.insert(name.to_owned(), value.to_owned());
            }
        }
    }

    fn header(&self) -> Option<HeaderValue> {
        let pairs: Vec<_> = self.0.iter().map(|(name, value)| format!("{name}={value}")).collect();
        let mut value = HeaderValue::from_str(&pairs.join("; ")).ok().filter(|v| !v.is_empty())?;
        value.set_sensitive(true);
        Some(value)
    }
}

impl Client {
    pub fn new(shared: Arc<Shared>) -> Self {
        let login = shared.login.get().cloned().flatten();
        let line = Line::new(shared.endpoint.clone());
        Self { shared, login, line, challenge: None, cookies: Cookies::default() }
    }

    /// Whether the server wants something else than what we sent. If so, it is worth another try.
    fn learn(&mut self, headers: &HeaderMap) -> bool {
        let offers =
            || headers.get_all(WWW_AUTHENTICATE).iter().filter_map(|offer| offer.to_str().ok());
        let Some(challenge) = offers().find_map(challenge) else {
            return !self.shared.wants_proof.load(SeqCst)
                && offers().any(|offer| {
                    offer
                        .split_ascii_whitespace()
                        .next()
                        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("Basic"))
                })
                && !self.shared.accepts_basic.swap(true, SeqCst);
        };
        self.challenge = Some(challenge);
        self.shared.wants_proof.store(true, SeqCst);
        true
    }

    fn authorization(&mut self, method: &Method, address: &str) -> Option<HeaderValue> {
        let Login { user, password } = self.login.as_ref()?;
        let text = match &mut self.challenge {
            Some(challenge) => {
                let method = HttpMethod::from(method.as_str());
                let context = AuthContext::new_with_method(
                    user.as_str(),
                    password.as_str(),
                    address,
                    None::<&[u8]>,
                    method,
                );
                Secret::new(challenge.respond(&context).ok()?.to_string())
            }
            // The server has to say first what to prove it with. That is no reason to reveal it.
            None if self.shared.wants_proof.load(SeqCst)
                || (!self.shared.target.encrypted && !self.shared.accepts_basic.load(SeqCst)) =>
            {
                return None;
            }
            None => {
                let pair = Secret::new(format!("{user}:{}", password.as_str()));
                Secret::new(format!("Basic {}", BASE64.encode(pair.as_bytes())))
            }
        };
        let mut value = HeaderValue::from_bytes(text.as_bytes()).ok()?;
        value.set_sensitive(true);
        Some(value)
    }

    /// Sends a request and waits until the answer begins. There is no deadline for a stream, as
    /// how long that takes is up to whoever feeds it.
    async fn send(
        &mut self,
        request: &Request,
        payload: Payload,
    ) -> Result<Response<Incoming>, Unanswered> {
        let shared = self.shared.clone();
        let host = &shared.target.host;
        let address = request.address();
        let mut headers = request.headers.clone();
        headers.insert(HOST, shared.endpoint.host_header(host)?);
        headers.insert(USER_AGENT, HeaderValue::from_static(USER));
        if let Some(value) = self.authorization(&request.method, &address) {
            headers.insert(AUTHORIZATION, value);
        }
        if let Some(value) = self.cookies.header() {
            headers.insert(COOKIE, value);
        }
        if request.method == Method::PUT {
            headers.insert(CONTENT_LENGTH, payload.len().into());
        }
        let limit = matches!(payload, Payload::Whole(_)).then_some(request.patience);
        let mut message = hyper::Request::new(payload);
        *message.method_mut() = request.method.clone();
        *message.uri_mut() = Uri::try_from(address)
            .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{}: {e}", request.path)))?;
        *message.headers_mut() = headers;

        let sender = self.line.ready(host).await?;
        let answer = async {
            Ok(sender.send_request(message).await.map_err(|e| Unanswered {
                was_sent: !e.is_canceled(),
                error: match e.is_parse() {
                    true => Error::new(
                        ErrorKind::Server,
                        text!("{host} is not a web server ({error})", error = e),
                    ),
                    // Nothing has ever worked here, so this is how some react if they expect TLS.
                    false
                        if e.is_incomplete_message()
                            && !shared.target.encrypted
                            && shared.home.get().is_none() =>
                    {
                        Error::lost(text!("{host} hung up. It may only support HTTPS"))
                    }
                    false => Error::lost(text!(
                        "{path}: the connection was lost ({error})",
                        error = e,
                        path = request.path
                    )),
                },
            }))
        };
        let answer = match limit {
            Some(limit) => deadline(limit, "answering", answer).await,
            None => answer.await,
        };
        let answer = answer.map_err(Unanswered::from).flatten();
        match &answer {
            Ok(answer) => self.cookies.take(answer.headers()),
            Err(_) => self.line.close(),
        }
        answer
    }

    /// Sends a request and does so again if there is reason to. Not if it may have changed something
    /// already.
    pub async fn fetch(&mut self, request: &Request) -> Result<Response<Incoming>, Refusal> {
        let mut request = request.clone();
        let mut pauses = PAUSES.into_iter();
        let mut may_learn = true;
        let mut tries = 2;
        loop {
            let payload = Payload::Whole(request.contents.clone());
            let response = match self.send(&request, payload).await {
                Ok(response) => response,
                // Servers hang up on idle connections, which may be just when we use them again.
                Err(Unanswered { error, was_sent })
                    if tries > 0
                        && (request.is_harmless() || !was_sent)
                        && error.kind == ErrorKind::ConnectionLost =>
                {
                    tries -= 1;
                    continue;
                }
                Err(Unanswered { error, .. }) => return Err(error.into()),
            };
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            if status.is_redirection() && !request.is_folder && leads_to_folder(&request, &response)
            {
                read_all(response.into_body(), request.patience, &request.path).await?;
                if request.method.as_str() == "PROPFIND" {
                    request.is_folder = true;
                    continue;
                }
                return Err(Refusal {
                    status: Some(status),
                    code: String::new(),
                    error: Error::new(
                        ErrorKind::RemoteChanged,
                        text!("{path}: it is now a folder", path = request.path),
                    ),
                });
            }
            let (refusal, is_lesson) = self.refusal(&request, response).await?;
            if is_lesson && may_learn {
                may_learn = false;
            } else if (request.is_harmless() || is_untouched(status))
                && refusal.error.is_transient()
                && let Some(pause) = pauses.next()
            {
                tracing::debug!(error = %refusal.error, "asking again");
                tokio::time::sleep(pause).await;
            } else {
                return Err(refusal);
            }
        }
    }

    /// Like [`fetch`](Self::fetch), and reads the whole answer.
    pub async fn call(&mut self, request: &Request) -> Result<String, Refusal> {
        let (head, body) = self.fetch(request).await?.into_parts();
        let answer = read_all(body, request.patience, &request.path).await?;
        // Some of it may have worked.
        if head.status == StatusCode::MULTI_STATUS && !request.is_harmless() {
            let failure =
                xml::failure(&answer).map_err(|error| error.context(&self.shared.target.host))?;
            if let Some((status, path)) = failure {
                let status = StatusCode::from_u16(status).ok();
                return Err(explain(&path, status.unwrap_or(StatusCode::MULTI_STATUS), None));
            }
        }
        Ok(answer)
    }

    /// Sends the next `length` bytes that come out of `source`, which is possible only once.
    pub async fn upload(
        &mut self,
        request: &Request,
        source: &Source,
        length: u64,
        sent: Option<Arc<AtomicU64>>,
    ) -> Result<(), Refusal> {
        let payload = Payload::Stream(Feed { source: source.clone(), left: length, sent });
        let response = self.send(request, payload).await.map_err(|unanswered| unanswered.error)?;
        if response.status().is_success() {
            read_all(response.into_body(), request.patience, &request.path).await?;
            return Ok(());
        }
        let refusal = self.refusal(request, response).await;
        // Probably still in the middle of sending.
        self.line.close();
        let (mut refusal, is_lesson) = refusal?;
        if is_lesson {
            refusal.error.kind = ErrorKind::ConnectionLost;
        }
        Err(refusal)
    }

    /// Also says whether there is something to be learned from it, and so another try worth it.
    async fn refusal(
        &mut self,
        request: &Request,
        response: Response<Incoming>,
    ) -> Result<(Refusal, bool)> {
        let (head, body) = response.into_parts();
        let answer = read_all(body, request.patience, &request.path).await?;
        let is_lesson = head.status == StatusCode::UNAUTHORIZED
            && self.learn(&head.headers)
            && self.login.is_some();
        let reason = match head.headers.get(LOCATION).and_then(|to| to.to_str().ok()) {
            Some(to) if head.status.is_redirection() => Some(text!("it has moved to {to}")),
            _ => xml::reason(&answer),
        };
        Ok((explain(&request.path.to_string(), head.status, reason), is_lesson))
    }

    /// `None` if there is nothing by that name.
    pub async fn look(&mut self, path: &RemotePath) -> Result<Option<Item>, Refusal> {
        match self.ask(Request::special("PROPFIND", path), "0").await {
            Ok(parts) => {
                let part = parts.into_iter().next();
                let status = part.as_ref().and_then(|part| part.status);
                match status.and_then(|status| StatusCode::from_u16(status).ok()) {
                    Some(StatusCode::NOT_FOUND) => Ok(None),
                    Some(status) if status.as_u16() >= 400 => {
                        Err(explain(&path.to_string(), status, None))
                    }
                    _ => Ok(part.map(|part| part.item)),
                }
            }
            Err(refusal) if refusal.error.kind == ErrorKind::NotFound => Ok(None),
            Err(refusal) => Err(refusal),
        }
    }

    pub async fn listing(&mut self, folder: &RemotePath) -> Result<xml::Listing> {
        let parts = self.ask(Request::special("PROPFIND", folder).folder(), "1").await?;
        Ok(xml::contents(absolute(folder).as_bytes(), parts))
    }

    pub async fn contents(&mut self, folder: &RemotePath) -> Result<Vec<Entry>> {
        let listing = self.listing(folder).await?;
        if listing.entries.is_empty()
            && listing.folder.as_ref().is_some_and(|found| !found.is_folder())
        {
            return Err(Error::new(ErrorKind::InvalidInput, text!("{folder} is not a folder")));
        }
        let empty = listing.folder.is_none() && listing.entries.is_empty();
        if let Some((status, path)) =
            listing.failures.into_iter().find(|(status, _)| empty || *status != 404)
        {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::MULTI_STATUS);
            return Err(explain(&String::from_utf8_lossy(&path), status, None).error);
        }
        Ok(listing.entries)
    }

    pub async fn space(&mut self, folder: &RemotePath) -> Result<Option<Space>> {
        let request = Request::special("PROPFIND", folder).folder();
        let answer = self.find(request, "0", xml::SPACE_QUESTION).await?;
        xml::space(&answer).map_err(|error| error.context(&self.shared.target.host))
    }

    async fn ask(&mut self, request: Request, depth: &str) -> Result<Vec<Part>, Refusal> {
        let answer = self.find(request, depth, xml::QUESTION).await?;
        Ok(xml::parts(&answer).map_err(|error| error.context(&self.shared.target.host))?)
    }

    async fn find(
        &mut self,
        request: Request,
        depth: &str,
        question: &'static str,
    ) -> Result<String, Refusal> {
        let mut request =
            request.header("depth", depth).header("content-type", "application/xml; charset=utf-8");
        request.contents = Bytes::from_static(question.as_bytes());
        self.call(&request).await
    }

    /// Fails with `AlreadyExists` if there is something by the new name.
    pub async fn rename(
        &mut self,
        from: &RemotePath,
        to: &RemotePath,
        is_folder: bool,
        replace: bool,
    ) -> Result<(), Refusal> {
        let target = &self.shared.target;
        let scheme = if target.encrypted { "https" } else { "http" };
        let authority = self.shared.endpoint.authority(&target.host);
        let bare = address(to, is_folder);
        let mut request = Request::special("MOVE", from)
            .patient()
            .header("overwrite", if replace { "T" } else { "F" });
        request.is_folder |= is_folder;
        let whole = request.clone().header("destination", format!("{scheme}://{authority}{bare}"));
        let bare = request.header("destination", bare);
        let is_bare = self.shared.wants_bare_destinations.load(SeqCst);
        let mut result = self.call(if is_bare { &bare } else { &whole }).await;
        // The standard answer if it is supposed to go to another server.
        if !is_bare
            && let Err(Refusal { status: Some(StatusCode::BAD_GATEWAY), .. }) = &result
            && self.call(&bare).await.is_ok()
        {
            tracing::debug!("the server goes by another name");
            self.shared.wants_bare_destinations.store(true, SeqCst);
            result = Ok(String::new());
        }
        match result {
            Err(mut refusal) if refusal.status == Some(StatusCode::PRECONDITION_FAILED) => {
                refusal.error = Error::already_exists(to);
                Err(refusal)
            }
            result => result.map(drop),
        }
    }
}

/// Answers that are given instead of doing anything.
fn is_untouched(status: StatusCode) -> bool {
    matches!(status, StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE)
}

/// Whether the server only misses the slash at the end.
fn leads_to_folder(request: &Request, response: &Response<Incoming>) -> bool {
    let to = response.headers().get(LOCATION).and_then(|to| to.to_str().ok()).unwrap_or_default();
    // It may be spelled differently, but not so that it leads elsewhere.
    xml::decode(xml::path_of(to)) == [request.path.as_bytes(), b"/"].concat()
}

pub fn explain(path: &str, status: StatusCode, reason: Option<String>) -> Refusal {
    let (kind, usual) = match status.as_u16() {
        401 => {
            (ErrorKind::AuthenticationFailed, text_later!("this takes a user name and password"))
        }
        403 => (ErrorKind::PermissionDenied, text_later!("access denied")),
        404 | 410 => (ErrorKind::NotFound, text_later!("no such file or folder")),
        405 | 501 => (ErrorKind::Unsupported, text_later!("the server does not allow this here")),
        408 | 429 | 502..=504 => (ErrorKind::ConnectionLost, ""),
        409 => (ErrorKind::NotFound, text_later!("the folder that it should be in does not exist")),
        412 => {
            (ErrorKind::RemoteChanged, text_later!("it was changed on the server in the meantime"))
        }
        413 => (ErrorKind::Server, text_later!("the server does not take files of this size")),
        423 => {
            (ErrorKind::PermissionDenied, text_later!("someone else is using it and has locked it"))
        }
        507 => (ErrorKind::Server, text_later!("there is no space left on the server")),
        _ => (ErrorKind::Server, ""),
    };
    let usual = localize(usual);
    let reason = match (reason, usual) {
        // What the server says about these is for programmers.
        (_, usual) if matches!(status.as_u16(), 401 | 404 | 412 | 423) => usual.to_owned(),
        (Some(reason), _) => reason,
        (None, "") => text!("the server answered “{status}”"),
        (None, usual) => usual.to_owned(),
    };
    let error = Error::new(kind, format!("{path}: {reason}"));
    Refusal { status: Some(status), code: String::new(), error }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let of = |path: &[u8], is_folder| address(&RemotePath::new(path), is_folder);
        assert_eq!(of(b"/a b/\xc3\xbc?#%", false), "/a%20b/%C3%BC%3F%23%25");
        assert_eq!(of(b"/a", true), "/a/");
        assert_eq!((of(b"/", true), of(b".", false)), ("/".into(), "/".into()));
        assert_eq!((of(b"a/b", false), of(b"./a", false)), ("/a/b".into(), "/a".into()));
        assert_eq!(of(b".hidden", false), "/.hidden");
    }

    #[test]
    fn cookies() {
        let mut cookies = Cookies::default();
        assert_eq!(cookies.header(), None);
        let mut take = |lines: &[&'static str]| {
            let mut headers = HeaderMap::new();
            for line in lines {
                headers.append(SET_COOKIE, HeaderValue::from_static(line));
            }
            cookies.take(&headers);
            cookies.header().map(|value| value.to_str().unwrap().to_owned()).unwrap_or_default()
        };
        assert_eq!(take(&["b=1=2; path=/; HttpOnly", "a=x", "nonsense"]), "a=x; b=1=2");
        assert_eq!(take(&["a=y", "b=deleted; expires=Thu, 01-Jan-1970 00:00:01 GMT"]), "a=y");
        assert_eq!(take(&["a=z; Max-Age=0"]), "");
    }

    #[test]
    fn challenges() {
        let digest = "Digest realm=\"files\", nonce=\"abc\", qop=\"auth,auth-int\"";
        for offer in [
            digest.to_owned(),
            digest.replace("Digest", "DIGEST"),
            format!("Basic realm=\"files\", {digest}"),
            format!("{digest}, Basic realm=\"other\""),
        ] {
            let challenge = challenge(&offer).unwrap();
            assert_eq!((&*challenge.realm, &*challenge.nonce), ("files", "abc"), "{offer}");
            assert_eq!(challenge.qop, Some(vec![Qop::AUTH]));
        }
        for offer in ["Basic realm=\"files\"", "Basic realm=\"my digest files\"", "Negotiate", ""] {
            assert_eq!(challenge(offer), None, "{offer}");
        }
    }
}
