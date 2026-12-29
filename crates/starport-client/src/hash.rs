//! Hashes of the files that somebody has selected.

use std::sync::{Arc, Mutex};

use starport_core::{HashAlgorithm, Progress, RemotePath, Result, hash_file};

use crate::{Client, lock};

/// Calculates the hashes of some files, one after another. Does nothing until it is asked to.
pub struct Hashing {
    client: Arc<Client>,
    paths: Vec<RemotePath>,
    algorithm: HashAlgorithm,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    files_done: usize,
    /// Of the current file, if the server could not do it.
    download: Option<Progress>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashProgress {
    /// From 0 to 1000. Missing while there is no telling, as servers do not say how far they are.
    pub permille: Option<u32>,
    /// The server cannot calculate the hash of the current file.
    pub is_downloading: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hashes {
    /// Just the hash of a single file. For several, there is a line for each that also has the name, which
    /// is what programs such as `sha256sum --check` read.
    pub text: String,
    /// Nothing had to be downloaded.
    pub by_server: bool,
}

impl Hashing {
    pub(crate) fn new(
        client: Arc<Client>,
        paths: Vec<RemotePath>,
        algorithm: HashAlgorithm,
    ) -> Self {
        Self { client, paths, algorithm, state: Mutex::default() }
    }

    /// Fails with the first file that there is no hash of. The message says which one that is.
    pub async fn calculate(&self) -> Result<Hashes> {
        *lock(&self.state) = State::default();
        let mut found = Vec::new();
        let mut by_server = true;
        for path in &self.paths {
            let note = |progress| lock(&self.state).download = Some(progress);
            let hash = hash_file(self.client.session(), path, self.algorithm, note).await;
            let hash = self.client.note(hash)?;
            by_server &= hash.by_server;
            found.push(hash.hex);
            let mut state = lock(&self.state);
            state.files_done += 1;
            state.download = None;
        }
        let text = match &found[..] {
            [only] => only.clone(),
            all => {
                names(&self.paths).iter().zip(all).map(|(name, hash)| line(name, hash)).collect()
            }
        };
        Ok(Hashes { text, by_server })
    }

    /// Cheap enough to call many times per second.
    pub fn progress(&self) -> HashProgress {
        let state = lock(&self.state);
        permille(state.files_done, self.paths.len(), state.download)
    }
}

fn permille(done: usize, all: usize, download: Option<Progress>) -> HashProgress {
    let part = download.and_then(|now| {
        let total = now.total.filter(|total| *total > 0)?;
        Some(now.transferred as f64 / total as f64)
    });
    let is_known = done > 0 || part.is_some();
    let share = (done as f64 + part.unwrap_or_default()) / all.max(1) as f64;
    HashProgress {
        permille: is_known.then(|| (share * 1000.0).clamp(0.0, 1000.0) as u32),
        is_downloading: download.is_some(),
    }
}

/// Below the deepest folder that has all of them, as a search finds files of the same name in several.
fn names(paths: &[RemotePath]) -> Vec<String> {
    let split = |path: &RemotePath| -> Vec<Vec<u8>> {
        path.as_bytes().split(|byte| *byte == b'/').map(<[u8]>::to_vec).collect()
    };
    let paths: Vec<_> = paths.iter().map(split).collect();
    let Some(first) = paths.first() else { return Vec::new() };
    let mut shared = first.len() - 1;
    for path in &paths {
        let same = first.iter().zip(path).take_while(|(one, other)| one == other).count();
        shared = shared.min(same).min(path.len() - 1);
    }
    let name = |path: &Vec<Vec<u8>>| path[shared..].join(&b'/');
    paths.iter().map(|path| String::from_utf8_lossy(&name(path)).into_owned()).collect()
}

/// The way GNU does it, including for names that would not fit into a line.
fn line(name: &str, hash: &str) -> String {
    let escaped = name.replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r");
    let mark = if escaped == name { "" } else { "\\" };
    format!("{mark}{hash}  {escaped}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_how_far_it_is() {
        let download = |transferred, total| Some(Progress { transferred, total });
        let of = |done, all, download| permille(done, all, download).permille;
        assert_eq!(of(0, 1, None), None);
        assert_eq!(of(0, 1, download(5, None)), None);
        assert_eq!(of(0, 1, download(5, Some(10))), Some(500));
        assert_eq!(of(1, 2, None), Some(500));
        assert_eq!(of(1, 2, download(5, Some(10))), Some(750));
        assert_eq!(of(0, 1, download(20, Some(10))), Some(1000));
        assert!(permille(0, 1, download(0, None)).is_downloading);
    }

    #[test]
    fn files_of_the_same_name_can_be_told_apart() {
        let of =
            |paths: &[&str]| names(&paths.iter().map(|path| (*path).into()).collect::<Vec<_>>());
        assert_eq!(of(&["/w/a", "/w/b"]), ["a", "b"]);
        assert_eq!(of(&["/w/a/x", "/w/b/x", "/w/x"]), ["a/x", "b/x", "x"]);
        assert_eq!(of(&["/w/ab/x", "/w/a/x"]), ["ab/x", "a/x"]);
        assert_eq!(of(&["/w/a", "/w/a/x"]), ["a", "a/x"]);
        assert_eq!(of(&["/a", "/b/a"]), ["a", "b/a"]);
    }

    #[test]
    fn lines_can_be_checked() {
        assert_eq!(line("b c", "12"), "12  b c\n");
        assert_eq!(line("b\\\nc", "12"), "\\12  b\\\\\\nc\n");
    }
}
