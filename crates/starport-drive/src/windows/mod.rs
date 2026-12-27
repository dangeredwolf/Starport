//! Drives in File Explorer.

mod codes;
mod files;
mod names;
mod winfsp;

use std::{
    io,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::Duration,
};

use starport_client::detach;
use starport_core::{Error, ErrorKind, RemotePath, Result};
use tokio::sync::mpsc;

use winfsp::Host;

use crate::{Drive, blocking, failed, lock, numbered, volume::Volume};
use files::Tree;
use starport_text::{text, text_later};

/// How long to wait for files that are about to be closed.
const GRACE: Duration = Duration::from_secs(2);

/// Whether drives are possible on this computer. They need WinFsp.
pub fn is_driver_installed() -> bool {
    winfsp::is_installed()
}

/// A drive that has a letter.
pub(crate) struct Mounted {
    letter: char,
    tree: Arc<Tree>,
    /// Gone once this is taken.
    host: Arc<Mutex<Option<Host>>>,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.tree.leaving.cancel();
        drop(lock(&self.host).take());
    }
}

impl Drive {
    /// Where it is, if it is mounted, such as `Z:\`.
    pub fn mounted(&self) -> Option<String> {
        let mounted = lock(&self.mounted);
        let mounted = mounted.as_ref().filter(|mounted| !mounted.tree.has_ended.load(Relaxed));
        mounted.map(|mounted| format!("{}:\\", mounted.letter))
    }

    /// Where something on the server is, if the drive is mounted and shows it.
    pub fn place(&self, path: &RemotePath) -> Option<String> {
        let (letter, tree) = {
            let mounted = lock(&self.mounted);
            let mounted =
                mounted.as_ref().filter(|mounted| !mounted.tree.has_ended.load(Relaxed))?;
            (mounted.letter, mounted.tree.clone())
        };
        let below = tree.path_of(path)?;
        Some(format!("{letter}:{}", String::from_utf16_lossy(&below)))
    }

    /// Makes it appear in File Explorer with this `title`. If somebody else has the `letter`, it gets
    /// another one. Returns where it is.
    pub async fn mount(&self, title: &str, letter: Option<char>) -> Result<String> {
        if !is_driver_installed() {
            return Err(Error::new(ErrorKind::Unsupported, text!("WinFsp is not installed")));
        }
        let tree = Arc::new(Tree::new(self.volume.clone()));
        let (files, title) = (tree.clone(), share_name(title));
        let work = move || start(&files, &title, letter);
        let (host, letter) = blocking(work)
            .await
            .map_err(|error| failed(&error, text_later!("couldn't mount the drive: {error}")))?;
        let mounted = Mounted { letter, tree, host: Arc::new(Mutex::new(Some(host))) };
        watch(&self.volume, &mounted);
        *lock(&self.mounted) = Some(mounted);
        Ok(format!("{letter}:\\"))
    }

    /// Fails while an app still uses a file on it, unless `force` is set.
    pub async fn unmount(&self, force: bool) -> Result<()> {
        let Some(mounted) = lock(&self.mounted).take() else { return Ok(()) };
        // The system takes a moment to close files, and others may be having a look at new ones.
        for _ in 0..GRACE.as_millis() / 50 {
            if force || !mounted.tree.is_in_use() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !force && mounted.tree.is_in_use() {
            *lock(&self.mounted) = Some(mounted);
            return Err(Error::new(
                ErrorKind::LocalIo,
                text!("a file on the drive is still in use"),
            ));
        }
        let tree = mounted.tree.clone();
        blocking(move || {
            drop(mounted);
            Ok(())
        })
        .await
        .map_err(|error| failed(&error, text_later!("couldn't remove the drive: {error}")))?;
        tree.close_all().await;
        Ok(())
    }

    /// Something was changed on the server by other means than the drive. Whoever is looking at that
    /// folder gets to see it.
    pub async fn look_again(&self, folder: &RemotePath) {
        self.volume.look_again(folder).await;
    }
}

fn start(tree: &Arc<Tree>, title: &str, letter: Option<char>) -> io::Result<(Host, char)> {
    let failure = |code| io::Error::other(text!("WinFsp says {code}", code = format!("{code:#x}")));
    let mut titles = numbered(title);
    let host = loop {
        let title = titles.next().ok_or(io::ErrorKind::AlreadyExists)?;
        match Host::new(&title, tree.clone())? {
            Err(codes::NAME_TAKEN | codes::FILE_EXISTS) => {}
            result => break result.map_err(failure)?,
        }
    };
    let taken = winfsp::taken_letters();
    let letters = letter.into_iter().chain(('D'..='Z').rev());
    let mut last =
        io::Error::new(io::ErrorKind::AlreadyExists, text!("all drive letters are taken"));
    for letter in letters.filter(|letter| !taken.contains(letter)) {
        match host.set_letter(letter) {
            Ok(()) => return Ok((host, letter)),
            Err(code) => last = failure(code),
        }
    }
    Err(last)
}

/// Lets those who are looking at a folder know when the server has something else in it.
fn watch(volume: &Arc<Volume>, mounted: &Mounted) {
    /// There is often more to come.
    const GATHER: Duration = Duration::from_millis(200);

    let (sender, mut changed) = mpsc::unbounded_channel();
    *lock(&volume.watcher) = Some(sender);
    let (tree, host) = (mounted.tree.clone(), mounted.host.clone());
    detach(async move {
        let leaving = tree.leaving.clone();
        let work = async {
            while let Some(first) = changed.recv().await {
                tokio::time::sleep(GATHER).await;
                let mut folders = std::collections::BTreeSet::from([first]);
                while let Ok(other) = changed.try_recv() {
                    folders.insert(other);
                }
                for folder in folders {
                    let news = tree.news(&folder).await;
                    if news.is_empty() {
                        continue;
                    }
                    let host = host.clone();
                    let tell = move || {
                        if let Some(host) = &*lock(&host) {
                            host.tell(&news);
                        }
                    };
                    let _ = tokio::task::spawn_blocking(tell).await;
                }
            }
        };
        leaving.run_until_cancelled(work).await;
    });
}

/// Explorer shows the last part of `\\Starport.~\Title`.
fn share_name(title: &str) -> String {
    let name: String = title
        .chars()
        .map(|letter| match letter {
            '\0'..='\x1f' | '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|' => '-',
            letter => letter,
        })
        .take(60)
        .collect();
    match name.trim_matches([' ', '.']) {
        "" => "Server".into(),
        name => name.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_title_is_possible() {
        assert_eq!(share_name("My Server"), "My Server");
        assert_eq!(share_name("me@[::1]:22/x"), "me@[--1]-22-x");
        assert_eq!(share_name(" .. "), "Server");
        assert_eq!(share_name("example.com."), "example.com");
    }
}
