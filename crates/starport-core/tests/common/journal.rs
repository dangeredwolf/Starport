//! A journal that keeps everything in memory, and can be cut off as if the app had been killed.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};

use starport_core::{Journal, Note, NoteKind};

#[derive(Debug, Default)]
pub struct Memory {
    notes: Mutex<HashMap<(NoteKind, Vec<u8>), Vec<u8>>>,
    /// Nothing is written down any more, as nobody is there to do it.
    pub is_dead: AtomicBool,
    pub is_cancelled: AtomicBool,
}

impl Journal for Memory {
    fn note(&self, note: Note) {
        if self.is_dead.load(SeqCst) {
            return;
        }
        let mut notes = self.notes.lock().unwrap();
        match note.value {
            Some(value) => notes.insert((note.kind, note.key), value),
            None => notes.remove(&(note.kind, note.key)),
        };
    }

    fn will_go_on(&self) -> bool {
        !self.is_cancelled.load(SeqCst)
    }
}

impl Memory {
    pub fn all(&self) -> Vec<Note> {
        let notes = self.notes.lock().unwrap();
        let note = |((kind, key), value): (&(NoteKind, Vec<u8>), &Vec<u8>)| Note {
            kind: *kind,
            key: key.clone(),
            value: Some(value.clone()),
        };
        notes.iter().map(note).collect()
    }

    pub fn count(&self, kind: NoteKind) -> usize {
        self.notes.lock().unwrap().keys().filter(|(found, _)| *found == kind).count()
    }

    /// What the app has when it starts again.
    pub fn restarted(&self) -> (Arc<Self>, Vec<Note>) {
        let notes = self.notes.lock().unwrap().clone();
        let journal = Self { notes: Mutex::new(notes), ..Self::default() };
        let all = journal.all();
        (Arc::new(journal), all)
    }
}
