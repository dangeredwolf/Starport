//! Keeps what is done at the same time from getting in each other's way.
//!
//! Servers only know paths. Whoever has asked for the path of something relies on it until the server
//! is done, and until the outcome is in the store. A single lock for that would not do: uploads can
//! take hours, and nothing else would get through. So everybody says what they rely on, and only
//! waits for those who are about to change that.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, MutexGuard},
};

use starport_core::Result;
use tokio::sync::Notify;

use crate::store::ItemId;

#[derive(Default)]
pub struct Claims {
    active: Mutex<Active>,
    released: Notify,
}

#[derive(Default)]
struct Active {
    last: u64,
    claims: HashMap<u64, Claim>,
}

#[derive(Default)]
pub struct Claim {
    /// What has to keep its path. This includes all folders on the way.
    pub paths: Vec<ItemId>,
    /// What gets another path, and everything in it.
    pub moves: Option<ItemId>,
    /// Names in folders that will stand for something else, or for nothing.
    pub names: Vec<(ItemId, Vec<u8>)>,
    pub lists: Option<Listing>,
}

pub struct Listing {
    folder: ItemId,
    /// Names that somebody else had a claim to since this began. The listing may be from before or
    /// after that.
    uncertain: HashSet<Vec<u8>>,
}

impl Listing {
    pub fn of(folder: ItemId) -> Self {
        Self { folder, uncertain: HashSet::new() }
    }

    fn note(&mut self, (folder, name): &(ItemId, Vec<u8>)) {
        if *folder == self.folder {
            self.uncertain.insert(name.clone());
        }
    }
}

impl Claim {
    fn is_in_the_way_of(&self, other: &Self) -> bool {
        self.moves.is_some_and(|id| other.paths.contains(&id))
            || other.moves.is_some_and(|id| self.paths.contains(&id))
            || self.names.iter().any(|name| other.names.contains(name))
    }
}

impl Claims {
    fn active(&self) -> MutexGuard<'_, Active> {
        self.active.lock().unwrap()
    }

    /// Waits until nobody is in the way of what `wanted` returns. That is asked again after each
    /// wait, as things may be elsewhere by then.
    ///
    /// Nobody may ask for a second claim while holding one, or two could wait for each other.
    pub async fn claim(&self, wanted: impl Fn() -> Result<Claim>) -> Result<Held<'_>> {
        loop {
            // From here on, so that nothing is missed between looking and waiting.
            let released = self.released.notified();
            if let Some(held) = self.try_claim(&wanted)? {
                return Ok(held);
            }
            released.await;
        }
    }

    fn try_claim(&self, wanted: impl Fn() -> Result<Claim>) -> Result<Option<Held<'_>>> {
        let mut active = self.active();
        let mut claim = wanted()?;
        if active.claims.values().any(|other| other.is_in_the_way_of(&claim)) {
            return Ok(None);
        }
        for other in active.claims.values_mut() {
            if let Some(listing) = &mut other.lists {
                claim.names.iter().for_each(|name| listing.note(name));
            }
            if let Some(listing) = &mut claim.lists {
                other.names.iter().for_each(|name| listing.note(name));
            }
        }
        active.last += 1;
        let number = active.last;
        active.claims.insert(number, claim);
        Ok(Some(Held { claims: self, number }))
    }

    /// Something was stored under a name that nobody could know before.
    pub fn stored(&self, folder: ItemId, name: &[u8]) {
        let name = (folder, name.to_vec());
        for claim in self.active().claims.values_mut() {
            if let Some(listing) = &mut claim.lists {
                listing.note(&name);
            }
        }
    }
}

/// A claim, until this is dropped.
pub struct Held<'a> {
    claims: &'a Claims,
    number: u64,
}

impl Held<'_> {
    /// Does something with the names that the listing says nothing reliable about. Nobody can start
    /// to change others before `work` is done.
    pub fn with_uncertain<T>(&self, work: impl FnOnce(&HashSet<Vec<u8>>) -> T) -> T {
        let active = self.claims.active();
        match active.claims.get(&self.number).and_then(|claim| claim.lists.as_ref()) {
            Some(listing) => work(&listing.uncertain),
            None => work(&HashSet::new()),
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.claims.active().claims.remove(&self.number);
        self.claims.released.notify_waiters();
    }
}
