//! Vaults of [Cryptomator](https://cryptomator.org), on any server.
//!
//! What is in a vault has paths of its own, which look as if there was a folder called
//! [`DECRYPTED`] next to the files that make up the vault:
//!
//! | | |
//! | --- | --- |
//! | `/files/Secrets/vault.cryptomator` | A file on the server, as is everything else in that folder |
//! | `/files/Secrets/decrypted.cryptomator/a.txt` | A file in the vault |
//!
//! [`Connector`] sits between a [`Session`](crate::Session) and the protocol and translates the latter
//! into the former. So everything that takes a path also works in a vault, and nothing else has to know
//! about them. As the paths are different, nothing that was meant for a vault can end up on the server
//! unencrypted: while the vault is locked, or if it is not there any more, they lead nowhere. The
//! server never gets to see them. That also goes for uploads that are continued days later.
//!
//! Listings leave that folder out, or else copying a vault would copy everything in it twice, and not
//! encrypted the second time. Apps offer it where there is a [`VAULT_FILE`] or a [`KEY_FILE`].
//!
//! Start reading at [`crypt`] for how things are encrypted, and at [`tree`] for where they are.

mod bulk;
mod config;
mod crypt;
mod remote;
mod stream;
mod tree;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

use starport_text::{text, text_later};

pub use config::{KEY_FILE, SHORTEST_PASSWORD, VAULT_FILE};
pub(crate) use remote::Connector;

use config::Locked;
use tree::{Raw, Single, Vault};

use crate::{
    Entry, EntryKind, Error, ErrorKind, Interaction, Remote, RemotePath, Result, Secret,
    SecretRequest, error::deadline,
};

/// What the folder with the contents of a vault is called, see [the module](self).
pub const DECRYPTED: &str = "decrypted.cryptomator";

/// The names that lead to something, from the top of a vault.
type Parts = Vec<Vec<u8>>;

const STEP: Duration = Duration::from_secs(30);

/// Which vault `path` is in, by the folder that has its files. `None` if it is not in any.
pub fn vault_of(path: &RemotePath) -> Option<RemotePath> {
    split(path).map(|(root, _)| root)
}

/// Where the contents of the vault in `folder` are.
pub fn contents_of(folder: &RemotePath) -> RemotePath {
    folder.join(DECRYPTED)
}

/// Whether these are the files of a vault.
pub fn is_vault<'a>(mut names: impl Iterator<Item = &'a [u8]>) -> bool {
    names.any(|name| name == VAULT_FILE.as_bytes() || name == KEY_FILE.as_bytes())
}

/// The folder of a vault, and what leads to `path` from the top of its contents.
fn split(path: &RemotePath) -> Option<(RemotePath, Parts)> {
    let bytes = path.as_bytes();
    let mut start = 0;
    for part in bytes.split(|byte| *byte == b'/') {
        if part == DECRYPTED.as_bytes() {
            let root = match start {
                0 => RemotePath::new("."),
                1 => RemotePath::new("/"),
                _ => RemotePath::new(&bytes[..start - 1]),
            };
            let rest = bytes[start + part.len()..].split(|byte| *byte == b'/');
            let rest = rest.filter(|name| !matches!(*name, b"" | b"."));
            return Some((root, rest.map(<[u8]>::to_vec).collect()));
        }
        start += part.len() + 1;
    }
    None
}

/// The vaults of a server that are open.
#[derive(Default)]
pub(crate) struct Vaults {
    open: Mutex<HashMap<RemotePath, Arc<Vault>>>,
    /// Nobody should be asked for the same password twice at the same time.
    asking: Mutex<HashMap<RemotePath, Arc<tokio::sync::Mutex<()>>>>,
    declined: AtomicU64,
    /// Without it, vaults only open by [`Vaults::try_password`].
    interaction: OnceLock<Arc<dyn Interaction>>,
}

/// A vault that needs a password, along with what is needed to try one.
pub(crate) struct Door {
    folder: RemotePath,
    locked: Arc<Locked>,
}

impl Vaults {
    pub fn ask_through(&self, interaction: Arc<dyn Interaction>) {
        let _ = self.interaction.set(interaction);
    }

    /// Lets go of the keys. Whoever still has the vault can do nothing with it any more.
    pub fn lock(&self, folder: &RemotePath) {
        if let Some(vault) = self.open.lock().unwrap().remove(folder) {
            vault.lock();
        }
    }

    pub fn lock_all(&self) {
        self.open.lock().unwrap().drain().for_each(|(_, vault)| vault.lock());
    }

    pub fn is_open(&self, folder: &RemotePath) -> bool {
        self.open.lock().unwrap().contains_key(folder)
    }

    /// Whether `path` is somewhere that cannot be looked at yet.
    pub fn is_locked(&self, path: &RemotePath) -> bool {
        vault_of(path).is_some_and(|folder| !self.is_open(&folder))
    }

    /// The vault that `path` is in, and where in there. `None` if it is not in any.
    pub(self) fn find(&self, path: &RemotePath) -> Result<Option<(Arc<Vault>, Parts)>> {
        let Some((folder, parts)) = split(path) else { return Ok(None) };
        let vault = self.open.lock().unwrap().get(&folder).cloned();
        let vault = vault.ok_or_else(|| locked(&folder))?;
        Ok(Some((vault, parts)))
    }

    fn opened(&self, folder: &RemotePath, opened: config::Opened) {
        self.insert(folder, Vault::new(folder.clone(), opened));
    }

    fn insert(&self, folder: &RemotePath, mut vault: Vault) {
        let mut open = self.open.lock().unwrap();
        // It may be open already. What uses that goes on, until this one is locked.
        if let Some(before) = open.get(folder) {
            vault.lock_with(before);
        }
        open.insert(folder.clone(), Arc::new(vault));
    }

    /// Unlocks a vault with whatever the user or the app says its password is. `door` gets what
    /// [`look`] finds.
    pub async fn unlock<F: Future<Output = Result<Door>>>(
        &self,
        folder: &RemotePath,
        door: impl FnOnce() -> F,
    ) -> Result<()> {
        let turn = self.asking.lock().unwrap().entry(folder.clone()).or_default().clone();
        let declined = self.declined.load(SeqCst);
        let _turn = turn.lock().await;
        if self.is_open(folder) {
            return Ok(());
        }
        let cancelled = || Error::new(ErrorKind::Cancelled, text!("the vault stays locked"));
        // While we were waiting.
        if self.declined.load(SeqCst) != declined {
            return Err(cancelled());
        }
        let door = door().await?;
        let Some(interaction) = self.interaction.get() else {
            return Err(locked(folder));
        };
        let id = door.locked.id();
        let mut retry = false;
        loop {
            let request =
                SecretRequest::Vault { folder: folder.to_string(), id: id.clone(), retry };
            let Some(password) = interaction.secret(request).await else {
                self.declined.fetch_add(1, SeqCst);
                return Err(cancelled());
            };
            if self.try_password(&door, password).await? {
                interaction.unlocked(&id);
                return Ok(());
            }
            retry = true;
        }
    }

    /// Returns whether this was the password.
    pub async fn try_password(&self, door: &Door, password: Secret) -> Result<bool> {
        let locked = door.locked.clone();
        let opened = work(move || locked.unlock(&password)).await?;
        let is_right = opened.is_some();
        if let Some(opened) = opened {
            self.opened(&door.folder, opened);
        }
        Ok(is_right)
    }
}

/// Why nothing can be done to `path`, which is the folder of a vault or in one.
pub fn locked(path: &RemotePath) -> Error {
    let folder = vault_of(path).unwrap_or_else(|| path.clone());
    Error::new(ErrorKind::Unsupported, text!("the vault in {folder} is locked"))
}

/// For what keeps a processor busy for a while.
async fn work<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Error::new(ErrorKind::Server, text!("internal error: {error}")))?
}

/// Reads what is needed to try passwords.
pub(crate) async fn look(remote: &mut dyn Remote, folder: &RemotePath) -> Result<Door> {
    deadline(STEP, text_later!("opening the vault"), async {
        let mut raw = Single(remote);
        let config = match raw.get(&folder.join(VAULT_FILE)).await {
            Ok(file) => Some(file),
            Err(error) if error.kind == ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let key = raw.get(&folder.join(KEY_FILE)).await.map_err(|error| match error.kind {
            ErrorKind::NotFound if config.is_none() => {
                Error::new(ErrorKind::NotFound, text!("{folder} is not a vault"))
            }
            _ => error,
        })?;
        let locked = Locked::parse(&key, config.as_deref())
            .map_err(|error| error.context(text!("cannot open the vault in {folder}")))?;
        Ok(Door { folder: folder.clone(), locked: Arc::new(locked) })
    })
    .await
}

/// A vault that is yet to be created. Making one up takes a while.
pub(crate) struct Plan(config::Created);

impl Plan {
    pub async fn new(password: Secret) -> Result<Self> {
        work(move || config::create(&password)).await.map(Self)
    }

    /// Creates `folder` and a vault in it, which is open from then on. Returns its ID.
    pub async fn carry_out(
        self,
        remote: &mut dyn Remote,
        folder: &RemotePath,
        vaults: &Vaults,
    ) -> Result<String> {
        let Self(config::Created { opened, id, key_file, vault_file }) = self;
        let vault = Vault::new(folder.clone(), opened);
        let mut raw = Single(remote);
        raw.make_dir(folder).await?;
        let make = async {
            // Without this file, there is nothing to open the vault with. So it comes first.
            raw.put(&folder.join(KEY_FILE), &key_file).await?;
            vault.make_top(&mut raw).await?;
            raw.put(&folder.join(VAULT_FILE), &vault_file).await
        };
        make.await.map_err(|error: Error| {
            error.context(text!("{folder} is there now, but the vault in it is not complete"))
        })?;
        vaults.insert(folder, vault);
        Ok(id)
    }
}

/// What listings of the folder of a vault show in addition, for apps to offer.
pub fn contents_entry() -> Entry {
    Entry { name: DECRYPTED.into(), metadata: crate::Metadata::new(EntryKind::Directory) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_into_vaults() {
        let check = |path: &str, folder: &str, rest: &[&str]| {
            let rest = rest.iter().map(|part| part.as_bytes().to_vec()).collect();
            assert_eq!(split(&path.into()), Some((folder.into(), rest)), "{path}");
        };
        check("/a/b/decrypted.cryptomator", "/a/b", &[]);
        check("/a/decrypted.cryptomator/b//c.txt", "/a", &["b", "c.txt"]);
        check("/decrypted.cryptomator/b", "/", &["b"]);
        check("decrypted.cryptomator/b", ".", &["b"]);
        check("a/decrypted.cryptomator/b", "a", &["b"]);
        // A vault in a vault is not opened.
        check("/a/decrypted.cryptomator/decrypted.cryptomator", "/a", &["decrypted.cryptomator"]);
        for path in ["/", ".", "/a/vault.cryptomator", "/a/decrypted.cryptomator2/b"] {
            assert_eq!(split(&path.into()), None, "{path}");
        }
    }
}
