use std::collections::{HashMap, HashSet};

use starport_core::{EntryKind, Error, ErrorKind, RemotePath, Result};
use starport_text::text;

use crate::Client;

/// Unix permissions while somebody edits them, of one file or of several at once. Where those differ, a
/// permission is neither on nor off, and stays what it is for each file until it is one or the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeEdit {
    pub on: u32,
    /// Those that are on for some files and off for others. None of them are in `on`.
    pub mixed: u32,
}

impl ModeEdit {
    /// Reading, writing and executing for the owner, the group and others, and what else there is.
    const ALL: u32 = 0o7777;

    /// What files with these permissions have in common.
    pub fn of(modes: impl IntoIterator<Item = u32>) -> Self {
        let (on, any) = modes
            .into_iter()
            .fold((Self::ALL, 0), |(on, any), mode| (on & mode, any | mode & Self::ALL));
        Self { on: on & any, mixed: any & !on }
    }

    /// From three or four octal digits. Without a fourth one in front, the special permissions are off.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let is_mode =
            matches!(text.len(), 3 | 4) && text.bytes().all(|digit| matches!(digit, b'0'..=b'7'));
        let on = is_mode.then(|| u32::from_str_radix(text, 8).ok()).flatten()?;
        Some(Self { on, mixed: 0 })
    }

    /// What [`parse`](Self::parse) reads. `None` as long as the files differ.
    pub fn octal(self) -> Option<String> {
        (self.mixed == 0).then(|| format!("{:03o}", self.on))
    }

    /// Turns one permission on or off for all files.
    pub fn with(self, permission: u32, is_on: bool) -> Self {
        let on = if is_on { self.on | permission } else { self.on & !permission };
        Self { on, mixed: self.mixed & !permission }
    }

    pub fn apply(self, mode: u32) -> u32 {
        self.on | mode & self.mixed
    }
}

impl Client {
    /// The permissions of these files, to be edited. Those of a link are the ones of what it leads to, as
    /// links have none themselves. If the server does not say, nothing is known about any of them, which is
    /// as if they differed in everything.
    pub async fn modes(&self, paths: &[RemotePath]) -> Result<ModeEdit> {
        let mut listed = Listed::new(self);
        let mut modes = Vec::with_capacity(paths.len());
        for path in paths {
            let mode = match listed.mode(path) {
                // As it is shown to the user. Asking about hundreds of files would take a while.
                Some(mode) => mode,
                None => match self.note(self.find_mode(path).await)?.1 {
                    Some(mode) => mode,
                    None => return Ok(ModeEdit { on: 0, mixed: ModeEdit::ALL }),
                },
            };
            modes.push(mode);
        }
        Ok(ModeEdit::of(modes))
    }

    /// Files that the server refuses to change do not keep the others from being changed.
    pub async fn set_modes(&self, paths: &[RemotePath], edit: ModeEdit) -> Result<()> {
        let mut listed = Listed::new(self);
        let mut failed = 0;
        let mut first = None;
        for path in paths {
            match self.note(self.set_mode(path, listed.mode(path), edit).await) {
                Ok(()) => {}
                Err(error) if error.is_transient() || is_about_the_server(&error) => {
                    return Err(error);
                }
                Err(error) => {
                    failed += 1;
                    first.get_or_insert(error);
                }
            }
        }
        match first {
            None => Ok(()),
            Some(error) if paths.len() == 1 => Err(error),
            Some(Error { kind, message }) => {
                let count = paths.len();
                Err(Error::new(kind, text!("{failed} of {count} were not changed. {message}")))
            }
        }
    }

    async fn set_mode(&self, path: &RemotePath, listed: Option<u32>, edit: ModeEdit) -> Result<()> {
        let (target, mode) = match listed {
            // Otherwise it matters what the permissions are by now.
            Some(mode) if edit.mixed == 0 => (path.clone(), Some(mode)),
            _ => self.find_mode(path).await?,
        };
        let mode = match mode {
            Some(mode) => mode,
            None if edit.mixed == 0 => 0,
            None => {
                let message = text!(
                    "{path}: the server does not say what the permissions are, so they can only be changed all at once"
                );
                return Err(Error::new(ErrorKind::Unsupported, message));
            }
        };
        let result = self.session().set_mode(&target, edit.apply(mode)).await;
        // Even if it failed, as that may have been after the server did it.
        for folder in HashSet::from([path.parent(), target.parent()]) {
            self.changed(&folder);
        }
        result
    }

    /// Asks the server, which may not say. Also says what a link leads to.
    async fn find_mode(&self, path: &RemotePath) -> Result<(RemotePath, Option<u32>)> {
        let session = self.session();
        let mut target = path.clone();
        let mut metadata = session.stat(path).await?;
        if metadata.kind == EntryKind::Symlink {
            target = session.resolve(path).await?;
            if target == *path {
                let message = text!("{path}: the server does not say where this link leads");
                return Err(Error::new(ErrorKind::Unsupported, message));
            }
            metadata = session.stat(&target).await?;
        }
        Ok((target, metadata.mode))
    }
}

/// What the latest listings say about permissions.
struct Listed<'a> {
    client: &'a Client,
    folders: HashMap<RemotePath, HashMap<Vec<u8>, u32>>,
}

impl<'a> Listed<'a> {
    fn new(client: &'a Client) -> Self {
        Self { client, folders: HashMap::new() }
    }

    /// `None` for links, too.
    fn mode(&mut self, path: &RemotePath) -> Option<u32> {
        let folder = path.parent();
        let client = self.client;
        let modes = self.folders.entry(folder).or_insert_with_key(|folder| {
            let listing = client.known(folder);
            let items = listing.iter().flat_map(|listing| listing.items.iter());
            items
                .filter(|item| item.kind != EntryKind::Symlink)
                .filter_map(|item| Some((item.raw_name.clone(), item.mode?)))
                .collect()
        });
        modes.get(path.file_name()?).copied()
    }
}

/// Then it is no use to go on with other files.
fn is_about_the_server(error: &Error) -> bool {
    matches!(
        error.kind,
        ErrorKind::Cancelled | ErrorKind::AuthenticationFailed | ErrorKind::Untrusted
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_files_have_in_common() {
        assert_eq!(ModeEdit::of([0o644]), ModeEdit { on: 0o644, mixed: 0 });
        assert_eq!(ModeEdit::of([0o100_644]).on, 0o644, "the type is none of our business");
        let edit = ModeEdit::of([0o644, 0o755, 0o600]);
        assert_eq!(edit, ModeEdit { on: 0o600, mixed: 0o155 });
        assert_eq!(edit.octal(), None);
        assert_eq!(ModeEdit::of([]), ModeEdit { on: 0, mixed: 0 });
    }

    #[test]
    fn leaves_alone_what_was_not_decided() {
        let edit = ModeEdit::of([0o644, 0o755]).with(0o020, true).with(0o001, false);
        assert_eq!([0o644, 0o755].map(|mode| edit.apply(mode)), [0o664, 0o774]);
        let edit = edit.with(0o100, false).with(0o010, false);
        assert_eq!(edit.octal().as_deref(), Some("664"));
        assert_eq!(edit.apply(0o7777), 0o664);
    }

    #[test]
    fn reads_and_writes_octal() {
        for (text, on) in [("644", 0o644), (" 0755 ", 0o755), ("2775", 0o2775), ("007", 0o007)] {
            assert_eq!(ModeEdit::parse(text), Some(ModeEdit { on, mixed: 0 }), "{text}");
        }
        for text in ["", "6", "64", "648", "+64", "06444", "rwx", "٦٤٤"] {
            assert_eq!(ModeEdit::parse(text), None, "{text}");
        }
        let octal = |on| ModeEdit { on, mixed: 0 }.octal().unwrap();
        assert_eq!([0, 0o44, 0o644, 0o4755].map(octal), ["000", "044", "644", "4755"]);
    }
}
