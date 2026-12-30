//! From one server to another, and then deleting the original if that is safe.

use std::sync::Arc;

use starport_text::text;

use super::{
    Existing, IS_NEW, Problem,
    bulk::follow,
    copy::{Origin, copy_as, name_of},
    copy_ledger::{CopyLedger, is_same_version},
    remove::remove,
    skipped, stops_everything,
    tally::Tally,
};
use crate::{
    BulkRemote, EntryKind, Error, ErrorKind, Fingerprint, Metadata, RemotePath, Result, Session,
    transfer::retry,
};

/// Like [`copy_entry`](super::copy_entry), and then deletes the original. That stays as it is if anything
/// couldn't be copied, and so does everything that appears or changes in a folder in the meantime, or
/// whose copy is not there any more. This is checked right before deleting, and not by the server as part
/// of it, so a change in between can still go unnoticed.
pub async fn move_entry(
    origin: Origin<'_>,
    to: &Session,
    folder: &RemotePath,
    existing: Existing,
    ledger: &CopyLedger,
) -> Result<(RemotePath, Vec<Problem>)> {
    move_as(origin, to, folder, name_of(origin.path)?, existing, ledger).await
}

/// Like [`move_entry`], but to `target` instead of into a folder. It never has another name on the way,
/// and the original stays if there is something at `target` already.
pub async fn move_entry_to(
    origin: Origin<'_>,
    to: &Session,
    target: &RemotePath,
    ledger: &CopyLedger,
) -> Result<Vec<Problem>> {
    let (folder, name) = (target.parent(), name_of(target)?);
    move_as(origin, to, &folder, name, Existing::Fail, ledger).await.map(|(_, problems)| problems)
}

async fn move_as(
    origin: Origin<'_>,
    to: &Session,
    folder: &RemotePath,
    name: &[u8],
    existing: Existing,
    ledger: &CopyLedger,
) -> Result<(RemotePath, Vec<Problem>)> {
    let Origin { session: from, path, kind } = origin;
    if ledger.is_complete() {
        // All that was missing the last time is to delete the original.
        let copy = ledger.root().expect("everything was copied");
        let is_outdated =
            |error: &Error| matches!(error.kind, ErrorKind::RemoteChanged | ErrorKind::Unsupported);
        match remove_original(origin, to, &copy, ledger, true).await {
            Ok(problems) if problems.iter().any(|problem| is_outdated(&problem.error)) => {}
            Err(error) if is_outdated(&error) => {}
            Err(error) if error.kind == ErrorKind::NotFound => return Ok((copy, vec![])),
            result => return without_original(path, copy, result),
        }
        // But some of it has to be copied again.
        ledger.set_complete(false);
    }
    // Better now than after copying for hours.
    from.removal_kind(path, Some(kind)).await?;
    if kind == EntryKind::Symlink
        && retry(from, || from.follow(path)).await?.kind == EntryKind::Directory
    {
        return Err(Error::new(
            ErrorKind::Unsupported,
            text!("{path} is a link to a folder, which can only be copied to another server"),
        ));
    }
    let (copy, mut problems) = copy_as(origin, to, folder, name, existing, ledger).await?;
    if !problems.is_empty() {
        let kept = text!("kept the original, as not everything in it was copied");
        let error = Error::new(ErrorKind::Unsupported, format!("{path}: {kept}"));
        problems.push(Problem { path: path.to_string(), error });
        return Ok((copy, problems));
    }
    ledger.set_complete(true);
    let result = remove_original(origin, to, &copy, ledger, false).await;
    without_original(path, copy, result)
}

fn without_original(
    path: &RemotePath,
    copy: RemotePath,
    result: Result<Vec<Problem>>,
) -> Result<(RemotePath, Vec<Problem>)> {
    match result {
        Ok(problems) => Ok((copy, problems)),
        Err(error) if stops_everything(&error) => Err(error),
        Err(error) => {
            let error = error.context(text!("copied, but couldn't delete the original"));
            Ok((copy, vec![Problem { path: path.to_string(), error }]))
        }
    }
}

async fn remove_original(
    origin: Origin<'_>,
    to: &Session,
    copy: &RemotePath,
    ledger: &CopyLedger,
    is_repeated: bool,
) -> Result<Vec<Problem>> {
    let Origin { session: from, path, kind } = origin;
    let bulk = match kind {
        EntryKind::Directory => to.open_bulk().await?,
        _ => None,
    };
    let moved = Moved { ledger, path, copy, to, bulk, is_repeated };
    remove(from, path, Some(kind), &Tally::default(), Some(&moved)).await
}

/// What may be deleted after it was copied.
pub(super) struct Moved<'a> {
    ledger: &'a CopyLedger,
    path: &'a RemotePath,
    copy: &'a RemotePath,
    to: &'a Session,
    bulk: Option<Arc<dyn BulkRemote>>,
    /// Some time has passed since everything was copied, so whatever may have changed stays. Otherwise
    /// it is enough that nothing says so, as not all servers can tell.
    is_repeated: bool,
}

impl Moved<'_> {
    pub(super) fn has_folder(&self, folder: &RemotePath) -> bool {
        folder.rebased(self.path, self.copy).is_some_and(|copy| self.ledger.has_folder(&copy))
    }

    fn is_same(&self, then: &Fingerprint, now: &Metadata) -> bool {
        now.kind != EntryKind::Directory
            && is_same_version(then, &now.fingerprint()).unwrap_or(!self.is_repeated)
    }

    /// Fails unless `found` at `path` is what was copied.
    pub(super) fn check_original(&self, path: &RemotePath, found: &Metadata) -> Result<()> {
        let Some(copied) = self.ledger.file(path) else {
            return Err(skipped(IS_NEW));
        };
        // What a link leads to is not deleted with it, so only the link itself matters.
        let is_link = found.kind == EntryKind::Symlink;
        let is_same = self.is_same(copied.link.as_ref().unwrap_or(&copied.source), found)
            && (copied.is_settled || !self.is_repeated);
        match is_link == copied.link.is_some() && is_same {
            true => Ok(()),
            false => Err(changed(path)),
        }
    }

    /// A missing destination means a retry must copy again, even for an empty folder.
    async fn destination(&self, destination: &RemotePath) -> Result<Metadata> {
        match follow(self.to, self.bulk.as_deref(), destination).await {
            Ok(found) => Ok(found),
            Err(error) if error.kind == ErrorKind::NotFound => Err(Error::new(
                ErrorKind::RemoteChanged,
                text!("{path} was deleted on the server in the meantime", path = destination),
            )),
            Err(error) if stops_everything(&error) => Err(error),
            // Whatever it is, it must not count as a problem with the server of the original.
            Err(error) => Err(Error::new(ErrorKind::RemoteChanged, error.message)),
        }
    }

    pub(super) async fn check_folder(&self, folder: &RemotePath) -> Result<()> {
        let copy = folder.rebased(self.path, self.copy).ok_or_else(|| changed(folder))?;
        if self.destination(&copy).await?.kind != EntryKind::Directory {
            return Err(changed(&copy));
        }
        Ok(())
    }

    /// Right before `path` is deleted. If `is_listed`, then the listing of its folder was checked just
    /// before.
    pub(super) async fn check(
        &self,
        from: &Session,
        bulk: Option<&dyn BulkRemote>,
        path: &RemotePath,
        is_listed: bool,
    ) -> Result<()> {
        let copied = self.ledger.file(path).ok_or_else(|| changed(path))?;
        let found = self.destination(&copied.destination).await?;
        if !self.is_same(&copied.stored, &found) {
            return Err(changed(&copied.destination));
        }
        // Without exact times, looking again says no more and takes another listing for every file.
        if is_listed && copied.source.modified_rounded {
            return Ok(());
        }
        let found = match bulk {
            Some(bulk) => retry(from, || bulk.stat(path)).await?,
            None => retry(from, || from.stat(path)).await?,
        };
        self.check_original(path, &found)
    }
}

fn changed(path: &RemotePath) -> Error {
    Error::new(ErrorKind::RemoteChanged, text!("{path} was changed on the server in the meantime"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Fake, Files};

    /// Moves `/from`, which has `a`, to `/to`. We never hear that `a` was deleted the first time, and
    /// `meanwhile` happens right after.
    async fn move_with(meanwhile: fn(&mut Files)) -> (Fake, Vec<Problem>) {
        let mut is_first = true;
        let from = Fake::new(move |files, step| {
            if step == "remove /from/a" && std::mem::take(&mut is_first) {
                meanwhile(files);
                return Err(Error::lost("cut off"));
            }
            Ok(())
        });
        let to = Fake::new(|_, _| Ok(()));
        from.state.lock().unwrap().folders.insert("/from".into());
        from.state.lock().unwrap().put("/from/a", "old", 1000);
        let origin = Origin {
            session: &Session::new(from.clone(), 2),
            path: &"/from".into(),
            kind: EntryKind::Directory,
        };
        let ledger = CopyLedger::default();
        let there = Session::new(to.clone(), 2);
        let moved = move_entry(origin, &there, &"/".into(), Existing::Fail, &ledger).await;
        assert_eq!(to.state.lock().unwrap().text("/from/a").unwrap(), "old");
        (from, moved.unwrap().1)
    }

    #[tokio::test(start_paused = true)]
    async fn deleting_again_spares_what_appeared_since() {
        let (from, problems) = move_with(|files| files.put("/from/a", "theirs", 10)).await;
        assert_eq!(from.state.lock().unwrap().text("/from/a").as_deref(), Some("theirs"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].error.kind, ErrorKind::RemoteChanged);
    }

    #[tokio::test(start_paused = true)]
    async fn deleting_again_is_fine_if_it_worked() {
        let (from, problems) = move_with(|_| {}).await;
        assert!(problems.is_empty(), "{problems:?}");
        let state = from.state.lock().unwrap();
        assert!(state.files.is_empty() && state.folders.is_empty());
    }
}
