//! Keeps two folders the same. One or both are on a server.
//!
//! This happens in two steps, so that people can see what is going to happen. [`compare`] looks at both
//! sides, without changing anything, and comes up with a [`Plan`]. [`apply`] carries that out.
//!
//! Servers do not say what has changed since the last time, and most do not keep the dates of files that
//! are uploaded. So what both sides had when they were last the same is written down in a [`Memory`].
//! Whatever is different from that has changed, and what is missing was deleted.
//!
//! Three rules hold here:
//!
//! 1. **Nothing is replaced or deleted that nobody has seen.** Each step is about a certain version of a
//!    file. If there is another one by then, the file is left alone and reported.
//! 2. **What cannot be read is not missing.** Nothing happens in a folder that could not be looked into on
//!    either side, nor to links, nor to anything that was excluded.
//! 3. **In doubt, files are read.** If neither the memory nor size and date tell whether two files are the
//!    same, their contents do.
//!
//! The one thing that goes unnoticed is a change to a file on a server within a second after it was sent
//! there, if the size stays the same and the server has neither more precise dates nor any other way to tell
//! versions apart. The alternative would be to read everything again that was just sent.

mod apply;
mod compare;
mod memory;
mod plan;
mod scan;

pub use apply::{Report, apply};
pub use compare::compare;
pub use memory::{Memory, Pair, local_identity};
pub use plan::{Action, Conflicts, End, Mode, Options, Plan, Reason, Step};
pub use scan::{Note, Why};
pub use starport_core::Site;

use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};

/// How far along it is. Cheap to read from anywhere.
#[derive(Debug, Default)]
pub struct Meter {
    found: AtomicU64,
    files: AtomicU64,
    files_done: AtomicU64,
    bytes: AtomicU64,
    bytes_done: AtomicU64,
    is_reading: AtomicBool,
    current: Mutex<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reading {
    /// Files and folders that were found while comparing.
    pub found: u64,
    /// Whether files are read to compare their contents. The numbers below are about that until it is over.
    pub is_reading: bool,
    /// Files to be sent or deleted.
    pub files: u64,
    pub files_done: u64,
    pub bytes: u64,
    pub bytes_done: u64,
    /// The file that was begun last.
    pub current: String,
}

impl Meter {
    pub fn read(&self) -> Reading {
        Reading {
            found: self.found.load(Relaxed),
            is_reading: self.is_reading.load(Relaxed),
            files: self.files.load(Relaxed),
            files_done: self.files_done.load(Relaxed),
            bytes: self.bytes.load(Relaxed),
            bytes_done: self.bytes_done.load(Relaxed),
            current: self.current.lock().unwrap().clone(),
        }
    }

    fn expect(&self, files: u64, bytes: u64) {
        for (counter, value) in [
            (&self.files, files),
            (&self.files_done, 0),
            (&self.bytes, bytes),
            (&self.bytes_done, 0),
        ] {
            counter.store(value, Relaxed);
        }
    }

    fn begin(&self, name: String) {
        *self.current.lock().unwrap() = name;
    }

    /// For one file, which may turn out larger or start over.
    fn share(&self, size: u64) -> Share<'_> {
        Share { meter: self, size, done: AtomicU64::new(0) }
    }
}

struct Share<'a> {
    meter: &'a Meter,
    size: u64,
    done: AtomicU64,
}

impl Share<'_> {
    fn update(&self, done: u64) {
        let done = done.min(self.size);
        let before = self.done.swap(done, Relaxed);
        self.meter.bytes_done.fetch_add(done.wrapping_sub(before), Relaxed);
    }

    fn finish(self) {
        self.update(self.size);
        self.meter.files_done.fetch_add(1, Relaxed);
    }
}
