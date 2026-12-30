//! Files and whole folders: copying either way, deleting, and looking through them.
//!
//! One bad file does not stop the rest. It is reported as a [`Problem`] at the end, and running
//! the same transfer again picks up only what is missing.
//!
//! Each operation has its own module, and they share these:
//!
//! - `names` and `place`: what to call something on the other side, and putting it there.
//! - `find`: what is in a folder, here or on a server. `walk` only looks, for searching.
//! - `exchange`: single files between two folders, for whoever knows which ones.
//! - `bulk`: how much happens at once, and trying again.
//! - `tally` and `copy_ledger`: how far along an operation is, and what it need not repeat.
//! - `journal`: how they remember that for longer than the app is running.

mod bulk;
mod copy;
mod copy_ledger;
mod download;
mod exchange;
mod find;
mod journal;
mod moving;
mod names;
mod place;
mod remove;
mod tally;
mod upload;
mod walk;

use std::sync::{Arc, Mutex};

use starport_text::{localize, text, text_later};

use crate::{Error, ErrorKind, Result, Session};

pub use {
    copy::{Origin, copy_entry},
    copy_ledger::CopyLedger,
    download::{download_entry, download_file, download_tree},
    exchange::{Exchange, Sent, Site, check_apart},
    journal::{Journal, Note, NoteKind, Part, Trail},
    moving::{move_entry, move_entry_to},
    names::{folded as folded_name, local_name, local_names, remote_name},
    remove::{remove_entry, remove_tree},
    tally::{FileProgress, Ledger, Tally, Totals},
    upload::{upload_copy, upload_file, upload_tree},
    walk::{Visit, walk},
};
pub(crate) use {journal::is_lasting, place::place};

/// What to do when the destination already has something by that name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    Fail,
    /// Files are replaced. Folders are merged, which never deletes anything from them.
    Replace,
    /// Use the next free name, such as `notes 2.txt`.
    KeepBoth,
}

#[derive(Debug, Clone)]
pub struct Problem {
    pub path: String,
    pub error: Error,
}

/// After these there is no point in going on to the next file.
fn stops_everything(error: &Error) -> bool {
    error.is_transient()
        || matches!(
            error.kind,
            ErrorKind::AuthenticationFailed
                | ErrorKind::Untrusted
                | ErrorKind::Cancelled
                | ErrorKind::NoSpace
        )
}

/// `reason` is one of those below.
fn skipped(reason: &str) -> Error {
    Error::new(ErrorKind::Unsupported, text!("skipped: {reason}", reason = localize(reason)))
}

fn every_name_is_taken() -> Error {
    Error::new(ErrorKind::AlreadyExists, text!("every name is taken"))
}

#[derive(Default)]
struct Problems(Arc<Mutex<Vec<Problem>>>);

impl Problems {
    /// Those that can be seen in `tally` as they happen, starting with none.
    fn of(tally: &Tally) -> Self {
        tally.problems.lock().unwrap().clear();
        Self(tally.problems.clone())
    }

    fn add(&self, path: impl std::fmt::Display, error: Error) {
        self.0.lock().unwrap().push(Problem { path: path.to_string(), error });
    }

    fn skipped(&self, path: impl std::fmt::Display, reason: &str) {
        self.add(path, skipped(reason));
    }

    /// Notes the error and carries on, unless it affects everything else too.
    fn tolerate<T>(&self, path: impl std::fmt::Display, result: Result<T>) -> Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if stops_everything(&error) => Err(error),
            Err(error) => {
                self.add(path, error);
                Ok(None)
            }
        }
    }

    /// For problems with one server. With two, whoever finds a problem notes which one it was.
    fn take(&self, session: &Session) -> Vec<Problem> {
        let problems = self.take_unnoted();
        for problem in &problems {
            session.note(&problem.error);
        }
        problems
    }

    fn take_unnoted(&self) -> Vec<Problem> {
        // They stay in the tally, for as long as it is not used again.
        self.0.lock().unwrap().clone()
    }
}

const LINK_TO_FOLDER: &str = text_later!("it is a link to a folder");
const LEADS_BACK: &str = text_later!("it seems to lead back to a folder that it is in");
const NOT_A_FILE: &str = text_later!("it is not a regular file");
const IS_NEW: &str = text_later!("it appeared while the folder was being moved");
const SAME_NAME: &str =
    text_later!("the other server cannot tell its name from that of another file");
