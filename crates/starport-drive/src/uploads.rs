//! Gets to the server what apps have written.

use std::{path::PathBuf, pin::pin, sync::Arc, time::Duration};

use starport_client::detach;
use starport_core::{
    Error, ErrorKind, Expect, Fingerprint, Metadata, RemotePath, Result, Session, Tally,
    upload_copy, upload_file, vault,
};
use starport_text::text;
use tokio::{sync::watch, time::Instant};

use crate::{
    drafts::{Draft, Outgoing, State},
    lock,
    volume::Volume,
};

/// How long the last step of an upload may take. It cannot be taken back.
const LAST_STEP: Duration = Duration::from_secs(20);

/// Goes on for as long as the drive is there.
pub async fn upload_all(volume: Arc<Volume>) {
    loop {
        let next = start_what_is_due(&volume);
        let wait = async {
            match next {
                Some(next) => tokio::time::sleep_until(next).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = volume.closing.cancelled() => return,
            () = volume.wake.notified() => {}
            () = wait => {}
        }
    }
}

/// Returns when to come back.
fn start_what_is_due(volume: &Arc<Volume>) -> Option<Instant> {
    let pace = &volume.options.pace;
    let mut state = lock(&volume.state);
    let spare = state
        .drafts
        .iter()
        .filter(|(path, draft)| !crate::state::State::is_detached(path) && draft.is_spare(pace));
    let spare: Vec<_> = spare.map(|(path, draft)| (path.clone(), draft.clone())).collect();
    for (path, draft) in spare {
        let modified = draft.state().modified;
        if state.drop_draft_unless(&path, |state| state.is_dirty) {
            state.show(&path, modified);
        }
    }
    let mut next = None;
    let mut wait_until =
        |time: Instant| next = Some(next.map_or(time, |next: Instant| next.min(time)));
    for (path, draft) in &state.drafts {
        if state.place(path).is_none() {
            continue;
        }
        match draft.due(pace) {
            Some(due) if due <= Instant::now() => {
                // Otherwise, whoever is done comes back here.
                let Ok(permit) = volume.uploads.clone().try_acquire_owned() else { continue };
                let (volume, draft) = (volume.clone(), draft.clone());
                detach(async move {
                    let work = volume.closing.run_until_cancelled(upload(&volume, &draft));
                    let is_done = work.await.unwrap_or(false);
                    drop(permit);
                    volume.observer.status_changed();
                    // If somebody has stopped it, they say when to go on.
                    if is_done {
                        volume.wake.notify_one();
                    }
                });
            }
            Some(due) => wait_until(due),
            None if !draft.state().is_dirty => wait_until(Instant::now() + pace.keep),
            None => {}
        }
    }
    next
}

async fn upload(volume: &Arc<Volume>, draft: &Arc<Draft>) -> bool {
    // Whoever moves something stops all uploads that have begun, and says when others can.
    let Ok(moving) = volume.moving.try_read() else { return false };
    let Ok(_sending) = draft.sending.try_lock() else { return false };
    let Some((outgoing, mut news)) = draft.begin(&volume.options.pace) else { return true };
    let place = lock(&volume.state).place(&outgoing.path);
    drop(moving);
    let Some(place) = place else {
        draft.rest();
        return true;
    };
    volume.observer.status_changed();
    let session = volume.client.session().for_drive();
    if session.is_locked(&place) {
        draft.failed(or_locked(&session, &place, vault::locked(&place)), &volume.options.pace);
        return true;
    }
    let work = async {
        draft.save()?;
        prepare(volume, &session, draft, &outgoing, &place).await
    };
    let (result, is_all) = match unless_pointless(work, &outgoing.tally, &mut news).await {
        (Some(Ok(expect @ Expect::Unchanged(_))), true) => {
            // The server may only support overwriting this file in place. Once that has begun, it
            // has to be finished, whatever is written in the meantime. So it gets a copy.
            let snapshot =
                Scrap(draft.content().with_extension(format!("{}.part", rand::random::<u64>())));
            let content = match tokio::fs::copy(draft.content(), &snapshot.0).await {
                Ok(_) => snapshot.0.clone(),
                Err(error) => {
                    tracing::warn!(%error, "uploading a file that others can write to");
                    draft.content()
                }
            };
            if news.has_changed().unwrap_or(false) {
                (None, false)
            } else {
                let work = send(&session, &content, &outgoing, &place, expect);
                let mut work = pin!(work);
                tokio::select! {
                    biased;
                    result = &mut work => (Some(result), true),
                    _ = news.changed() => match session.is_overwriting() {
                        true => (Some(work.await), false),
                        false => (finish_if_late(work, &outgoing.tally).await, false),
                    },
                }
            }
        }
        (Some(Ok(expect)), true) => {
            let content = draft.content();
            let work = send(&session, &content, &outgoing, &place, expect);
            unless_pointless(work, &outgoing.tally, &mut news).await
        }
        // The next upload goes on from here.
        (Some(Ok(_)), false) | (None, _) => (None, false),
        (Some(Err(error)), is_all) => (Some(Err(error)), is_all),
    };
    let Some(result) = result else {
        draft.rest();
        return true;
    };
    let pace = &volume.options.pace;
    match volume.client.note(result) {
        Ok(metadata) => {
            volume.reads.forget(&place);
            volume.put(&outgoing.path, Some(&metadata));
            settle(volume, draft, &outgoing.path, metadata.fingerprint(), is_all, &news);
        }
        Err(error) if error.kind == ErrorKind::LocalChanged => draft.rest(),
        Err(error) if matches!(error.kind, ErrorKind::RemoteChanged | ErrorKind::AlreadyExists) => {
            tracing::info!(%place, "somebody else has changed a file");
            if let Err(error) =
                keep_both(volume, &session, draft, &outgoing, &place, &mut news).await
            {
                match error.kind {
                    ErrorKind::LocalChanged => draft.rest(),
                    _ => draft.failed(or_locked(&session, &place, error), pace),
                }
            }
        }
        Err(error) => {
            tracing::info!(%place, %error, "an upload failed");
            draft.failed(or_locked(&session, &place, error), pace);
        }
    }
    true
}

/// Once a locked vault is open again, uploads go on by themselves.
fn or_locked(session: &Session, place: &RemotePath, error: Error) -> Error {
    match session.is_locked(place) {
        true => Error { kind: ErrorKind::Unreachable, ..vault::locked(place) },
        false => error,
    }
}

/// Also returns whether nothing was written in the meantime.
async fn unless_pointless<T>(
    work: impl Future<Output = Result<T>>,
    tally: &Tally,
    news: &mut watch::Receiver<u64>,
) -> (Option<Result<T>>, bool) {
    let mut work = pin!(work);
    tokio::select! {
        biased;
        result = &mut work => return (Some(result), true),
        _ = news.changed() => {}
    }
    (finish_if_late(work, tally).await, false)
}

/// The server may be putting it in place already, and we had better know about that.
async fn finish_if_late<T>(
    work: impl Future<Output = Result<T>>,
    tally: &Tally,
) -> Option<Result<T>> {
    let totals = tally.totals();
    match totals.counted && totals.bytes_done >= totals.bytes {
        true => tokio::time::timeout(LAST_STEP, work).await.ok(),
        false => None,
    }
}

fn settle(
    volume: &Volume,
    draft: &Draft,
    path: &RemotePath,
    base: Fingerprint,
    is_all: bool,
    news: &watch::Receiver<u64>,
) {
    let mut volume_state = lock(&volume.state);
    let mut state = draft.state();
    let is_all = is_all && !news.has_changed().unwrap_or(false);
    state.sent(base, is_all);
    let modified = state.modified;
    drop(state);
    // Otherwise, editors would think that somebody else has written to it.
    volume_state.show(path, modified);
    drop(volume_state);
    // Somebody may have written to it by now.
    if let Err(error) = draft.save() {
        tracing::warn!(%error, "it would be lost by quitting");
    }
}

/// Returns what the upload may replace, which is an empty file of ours if nobody else should see it.
async fn prepare(
    volume: &Volume,
    session: &Session,
    draft: &Draft,
    outgoing: &Outgoing,
    place: &RemotePath,
) -> Result<Expect> {
    if let Some(base) = outgoing.base {
        return Ok(Expect::Unchanged(base));
    }
    let Some(mode) = outgoing.mode.filter(|mode| mode & 0o077 == 0) else {
        return Ok(Expect::Absent);
    };
    // Nobody else should get to see it, not even while it is being uploaded.
    let created = match left_exposed(session, draft, place).await? {
        Some(created) => created,
        None => {
            let empty = Scrap(draft.content().with_extension("empty.part"));
            tokio::fs::write(&empty.0, []).await.map_err(|error| {
                starport_core::Error::new(ErrorKind::LocalIo, text!("cannot save a file: {error}"))
            })?;
            // With this tally, it is too late to stop as soon as it begins. If we did not remember that
            // the file is ours, the next upload would take it for somebody else's.
            upload_file(session, &empty.0, place, Expect::Absent, &outgoing.tally).await?
        }
    };
    draft.state().exposed = Some(created.clone());
    let mode = match session.set_mode(place, mode).await {
        Ok(()) => Some(mode),
        // Not every server has permissions.
        Err(error) if error.kind == ErrorKind::Unsupported => created.mode,
        Err(error) => {
            if session.remove_file(place).await.is_ok() {
                draft.state().exposed = None;
            }
            return Err(error);
        }
    };
    let base = session.fingerprint(place).await.unwrap_or(created.fingerprint());
    let mut state = draft.state();
    state.exposed = None;
    state.base = Some(base);
    drop(state);
    volume.put(&outgoing.path, Some(&Metadata { mode, ..created }));
    draft.save()?;
    Ok(Expect::Unchanged(base))
}

/// The empty file of an earlier attempt, if it is still there and nobody has written to it.
async fn left_exposed(
    session: &Session,
    draft: &Draft,
    place: &RemotePath,
) -> Result<Option<Metadata>> {
    let Some(created) = draft.state().exposed.clone() else { return Ok(None) };
    // Changing permissions may have worked although the answer got lost, and can count as a revision.
    let content = |found: Fingerprint| Fingerprint { revision: None, ..found };
    match session.fingerprint(place).await {
        Ok(found) if content(found) == content(created.fingerprint()) => Ok(Some(created)),
        Err(error) if error.is_transient() => Err(error),
        _ => Ok(None),
    }
}

async fn send(
    session: &Session,
    content: &std::path::Path,
    outgoing: &Outgoing,
    place: &RemotePath,
    expect: Expect,
) -> Result<Metadata> {
    let new_mode = outgoing.mode.filter(|_| outgoing.base.is_none());
    let mut metadata = upload_file(session, content, place, expect, &outgoing.tally).await?;
    if let Some(mode) = new_mode.filter(|mode| mode & 0o111 != 0 && mode & 0o077 != 0) {
        // Programs should still be programs. The rest is up to the server.
        let now = metadata.mode.unwrap_or(0o644);
        let wanted = now | (now >> 2 & 0o111 & mode);
        if wanted != now && session.set_mode(place, wanted).await.is_ok() {
            metadata.mode = Some(wanted);
        }
    }
    Ok(metadata)
}

/// A file that is deleted once it was of use, or when the upload is given up.
struct Scrap(PathBuf);

impl Drop for Scrap {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Somebody else has changed the file, so nobody's work should be lost.
async fn keep_both(
    volume: &Volume,
    session: &Session,
    draft: &Draft,
    outgoing: &Outgoing,
    place: &RemotePath,
    news: &mut watch::Receiver<u64>,
) -> Result<()> {
    let found = match session.follow(place).await {
        Ok(found) => found,
        Err(error) if error.kind == ErrorKind::NotFound => {
            // Deleted elsewhere, but this one is newer.
            draft.state().base = None;
            volume.put(&outgoing.path, None);
            draft.rest();
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let content = draft.content();
    let work = upload_copy(session, &content, place, &outgoing.tally);
    let (result, is_all) = unless_pointless(work, &outgoing.tally, news).await;
    let Some((copy, metadata)) = result.transpose()? else {
        draft.rest();
        return Ok(());
    };
    volume.reads.forget(place);
    volume.put(&outgoing.path, Some(&found));
    if let Some(name) = copy.file_name() {
        volume.put(&outgoing.path.parent().join(name), Some(&metadata));
    }
    // As long as nobody can write to it, this does not change any more.
    let is_needed = |_: &State| !is_all || news.has_changed().unwrap_or(false);
    if !lock(&volume.state).drop_draft_unless(&outgoing.path, is_needed) {
        // Our copy did not replace the original. The next edit must still
        // conflict with it, even if it arrived while we were making that copy.
        draft.rest();
    }
    volume.observer.kept_both(place, &copy);
    Ok(())
}
