//! Storing files, which takes a single request for each. If the connection drops, there is no way to
//! go on from there.

use std::sync::{
    Arc, Mutex,
    atomic::{
        AtomicBool, AtomicU64,
        Ordering::{Relaxed, SeqCst},
    },
};

use hyper::{Method, StatusCode};
use starport_text::text;
use tokio::{runtime::Handle, sync::OwnedMutexGuard};

use super::{
    http::{Client, Request, Shared, WORKING},
    xml::Item,
};
use crate::{
    Error, ErrorKind, Expect, RemotePath, Result,
    http::{Refusal, Source, Writer, feed},
    remote::temporary_name,
};

/// Many servers write straight into the file. So larger new ones get their name only once they are
/// complete, which takes another request. Small ones are there in no time.
const DIRECT: u64 = 1 << 20;

/// What the tries to store a file have in common. The server is told to delete what is left of them
/// when this is dropped.
pub struct Attempt {
    shared: Arc<Shared>,
    path: RemotePath,
    /// Only the last one is in use.
    temporaries: Mutex<Vec<RemotePath>>,
    /// Servers may lock a file while they receive it, and take a while to notice that a connection
    /// is gone.
    has_begun: AtomicBool,
    /// This one has to go by its own name right away.
    is_direct: AtomicBool,
}

impl Attempt {
    pub fn new(shared: Arc<Shared>, path: &RemotePath) -> Self {
        let is_direct = shared.refuses_temporary.load(SeqCst);
        Self {
            shared,
            path: path.clone(),
            temporaries: Mutex::default(),
            has_begun: AtomicBool::new(false),
            is_direct: AtomicBool::new(is_direct),
        }
    }

    fn temporary(&self) -> RemotePath {
        let mut names = self.temporaries.lock().unwrap();
        if names.is_empty() {
            names.push(self.new_name());
        }
        names[names.len() - 1].clone()
    }

    fn use_another_name(&self) {
        self.temporaries.lock().unwrap().push(self.new_name());
    }

    fn new_name(&self) -> RemotePath {
        self.path.sibling(temporary_name(&self.path, "upload"))
    }
}

/// Whether this may well be about what is left of an earlier try.
fn is_ours(refusal: &Refusal, is_again: bool) -> bool {
    is_again && refusal.status == Some(StatusCode::LOCKED)
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let left = std::mem::take(self.temporaries.get_mut().unwrap());
        if left.is_empty() {
            return;
        }
        let Ok(runtime) = Handle::try_current() else { return };
        let shared = self.shared.clone();
        runtime.spawn(async move {
            let mut client = Client::new(shared);
            for path in left {
                if let Err(Refusal { error, .. }) =
                    client.call(&Request::new(Method::DELETE, &path)).await
                    && error.kind != ErrorKind::NotFound
                {
                    tracing::warn!(%error, "left a temporary file behind");
                }
            }
        });
    }
}

/// Existing files are written to directly. Moving another file there would make it a different one
/// for the server: what it was shared with, its older versions and its permissions would be lost.
pub fn open(
    client: OwnedMutexGuard<Client>,
    path: &RemotePath,
    size: u64,
    expect: Expect,
    original: Option<Item>,
    attempt: Arc<Attempt>,
) -> Result<Writer> {
    expect.check(path, original.as_ref().map(|item| &item.metadata))?;
    let is_aside = original.is_none() && size > DIRECT && !attempt.is_direct.load(SeqCst);
    let (sender, source) = feed();
    let confirmed = Arc::new(AtomicU64::new(0));
    let direct_sent = (!is_aside).then(|| Arc::new(AtomicU64::new(0)));
    let requests = {
        let (path, confirmed, direct_sent) = (path.clone(), confirmed.clone(), direct_sent.clone());
        async move {
            match is_aside {
                true => store_aside(client, &path, size, expect, &source, &attempt).await,
                false => {
                    let direct_sent = direct_sent.expect("set for direct writes");
                    store(client, &path, size, expect, original, &source, &attempt, direct_sent)
                        .await
                }
            }?;
            confirmed.store(size, Relaxed);
            Ok(())
        }
    };
    let mut writer = Writer::new(path, 0..size, u64::MAX, sender, confirmed, Box::pin(requests));
    if let Some(direct_sent) = direct_sent {
        writer = writer.with_direct_sent(direct_sent);
    }
    Ok(writer)
}

fn put(path: &RemotePath) -> Request {
    let mut request = Request::new(Method::PUT, path);
    // Some copy what they have received to where it belongs before they answer.
    request.patience = WORKING;
    request
}

async fn store_aside(
    mut client: OwnedMutexGuard<Client>,
    path: &RemotePath,
    size: u64,
    expect: Expect,
    source: &Source,
    attempt: &Attempt,
) -> Result<()> {
    let is_again = attempt.has_begun.swap(true, SeqCst);
    let temporary = attempt.temporary();
    let mut result = client.upload(&put(&temporary), source, size, None).await;
    if result.is_ok() {
        // Never replaces anything, as there was nothing when we looked.
        result = client.rename(&temporary, path, false, false).await;
    }
    let Err(refusal) = result else {
        attempt.temporaries.lock().unwrap().pop();
        return Ok(());
    };
    if is_ours(&refusal, is_again) {
        attempt.use_another_name();
        return Err(Error::lost(refusal.error.message));
    }
    Err(match (refusal.error.kind, refusal.status) {
        (ErrorKind::AlreadyExists, _) if expect == Expect::Anything => {
            Error::lost(text!("{path} was created just now"))
        }
        (_, Some(StatusCode::PAYLOAD_TOO_LARGE | StatusCode::INSUFFICIENT_STORAGE)) => {
            refusal.error
        }
        // Perhaps it is only about the name, or about moving files.
        (ErrorKind::PermissionDenied | ErrorKind::Unsupported | ErrorKind::Server, Some(_)) => {
            tracing::debug!(error = %refusal.error, "trying again without a temporary file");
            attempt.is_direct.store(true, SeqCst);
            Error::lost(refusal.error.message)
        }
        _ => refusal.error,
    })
}

#[allow(clippy::too_many_arguments)]
async fn store(
    mut client: OwnedMutexGuard<Client>,
    path: &RemotePath,
    size: u64,
    expect: Expect,
    original: Option<Item>,
    source: &Source,
    attempt: &Attempt,
    direct_sent: Arc<AtomicU64>,
) -> Result<()> {
    let shared = attempt.shared.clone();
    let mut request = put(path);
    // Makes the server check for itself, which leaves no gap between looking and replacing.
    let condition = match expect {
        _ if shared.lacks_conditions.load(SeqCst) => None,
        Expect::Anything => None,
        Expect::Absent => Some(("if-none-match", "*".to_owned())),
        Expect::Unchanged(_) => {
            original.as_ref().and_then(Item::tag).map(|tag| ("if-match", tag.to_owned()))
        }
    };
    let has_condition = condition.is_some();
    let is_again = attempt.has_begun.swap(true, SeqCst);
    if let Some((name, value)) = condition {
        request = request.header(name, value);
    }
    let Err(refusal) = client.upload(&request, source, size, Some(direct_sent.clone())).await
    else {
        if attempt.is_direct.load(SeqCst) {
            // It worked without one, so this saves the other files the detour.
            shared.refuses_temporary.store(true, SeqCst);
        }
        return Ok(());
    };
    if refusal.status.is_some() {
        // The server answered with an explicit refusal rather than cutting off our write.
        direct_sent.store(0, SeqCst);
    }
    match refusal.status {
        Some(StatusCode::PRECONDITION_FAILED) if has_condition => {
            let current = client.look(path).await?;
            expect.check(path, current.as_ref().map(|item| &item.metadata))?;
        }
        Some(StatusCode::BAD_REQUEST | StatusCode::NOT_IMPLEMENTED) if has_condition => {}
        _ if is_ours(&refusal, is_again) => return Err(Error::lost(refusal.error.message)),
        _ => return Err(refusal.error),
    }
    // All is as it should be, so it is the condition that the server does not understand. Then it is
    // up to us to look first.
    tracing::debug!(error = %refusal.error, "trying again without a condition");
    shared.lacks_conditions.store(true, SeqCst);
    Err(Error::lost(refusal.error.message))
}
