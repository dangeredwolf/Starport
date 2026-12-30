//! What every Starport app does around a [`Session`](starport_core::Session): reading addresses, asking for
//! passwords no more often than necessary, sharing listings, and copying several things at once.
//!
//! The apps bring what differs between systems: dialogs, a place for secrets, windows, and words in the
//! language of the user. Nothing here blocks, and everything may be called from any thread.

mod auth;
mod bookmarks;
mod client;
mod edits;
mod explore;
mod files;
mod hash;
mod listings;
mod measure;
mod modes;
mod pins;
mod queue;
mod runtime;
mod search;
mod server;
mod settings;
pub mod store;
mod transfer;
mod tunnels;

use std::sync::{Mutex, MutexGuard, PoisonError};

pub use auth::{Answer, Presence, Prompter, SecretPurpose};
pub use bookmarks::{BlockedFolder, Bookmark, Bookmarks, find_bookmarks, read_bookmarks};
pub use client::{Client, SUDO_LIMIT, SudoPrompt};
pub use edits::{EditFailure, EditStep, EditTracker, FileStamp};
pub use files::{FileItem, permissions};
pub use hash::{HashProgress, Hashes, Hashing};
pub use listings::Listing;
pub use measure::{Measure, Measured, Measurement};
pub use modes::ModeEdit;
pub use pins::PinStore;
pub use queue::{Direction, HostClient, Need, Queue, QueueHost, Roots, Rules, ServerRef, Status};
pub use runtime::{Running, cancelled, caught, caught_now, detach, enter, run, run_blocking, wait};
pub use search::{Hit, Search, SearchState};
pub use server::{Address, Jump, JumpChoice, JumpChoices, KnownServer, Scheme, SshSetup};
pub use settings::{
    AppSettings, ClearRule, ClickAction, ConflictRule, DriveMode, FolderEditor, HistoryRule,
    LaunchMode, MOST_TRANSFERS, SettingChange, SettingsStore, Terminal, folder_editors, terminals,
};
pub use transfer::{
    Attempt, ClientLink, ConflictAnswer, Conflicts, Files, Finished, Item, Progress, Resolution,
    State, Transfer, Work, overall, progress, summary, without_path,
};
pub use tunnels::{SavedTunnel, TunnelCenter, TunnelObserver, TunnelPhase, TunnelReport};

/// A panic elsewhere is no reason to stop working, as nothing is left half done while locked.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
