//! How version 4.1 keeps requests from being carried out twice. Each is in one of a number of slots, and
//! counted there. That number is also how many may be under way at once, on all connections together.

use std::sync::Mutex;

use tokio::sync::Notify;

/// For ourselves, whatever the server puts up with.
pub const MOST_SLOTS: u32 = 256;

pub struct Slots {
    state: Mutex<State>,
    /// For what somebody is waiting for, and for everything else.
    urgent: Notify,
    ordinary: Notify,
}

struct State {
    slots: Vec<Slot>,
    /// How many of these the server wants us to use at the moment.
    limit: usize,
}

#[derive(Clone, Default)]
struct Slot {
    /// Of the last request in it.
    number: u32,
    is_taken: bool,
    /// We never heard whether the server got the last request.
    is_doubtful: bool,
}

/// The use of one slot, for one request. It is doubtful afterwards unless settled.
pub struct Seat<'a> {
    slots: &'a Slots,
    pub slot: u32,
    /// Of the request that is to be sent.
    pub number: u32,
    pub highest: u32,
    /// The server may or may not have seen a request of that number already. Another has to find out,
    /// one that does nothing.
    pub is_doubtful: bool,
}

impl Slots {
    pub fn new(count: u32) -> Self {
        let count = count.clamp(1, MOST_SLOTS) as usize;
        let state = State { slots: vec![Slot::default(); count], limit: count };
        Self { state: Mutex::new(state), urgent: Notify::new(), ordinary: Notify::new() }
    }

    /// Transfers leave some for browsing, which never waits for them.
    pub async fn take(&self, is_urgent: bool) -> Seat<'_> {
        loop {
            let freed = if is_urgent { &self.urgent } else { &self.ordinary }.notified();
            if let Some(seat) = self.try_take(is_urgent) {
                return seat;
            }
            freed.await;
        }
    }

    fn try_take(&self, is_urgent: bool) -> Option<Seat<'_>> {
        let mut state = self.state.lock().unwrap();
        let limit = state.limit;
        let usable = &state.slots[..limit];
        let reserve = if is_urgent { 0 } else { (limit / 4).min(4) };
        if usable.iter().filter(|slot| !slot.is_taken).count() <= reserve {
            return None;
        }
        // The lowest, so that the server can do with fewer. But rather one that takes no finding out.
        let is_free = |slot: &Slot| !slot.is_taken && !slot.is_doubtful;
        let slot = usable
            .iter()
            .position(is_free)
            .or_else(|| usable.iter().position(|slot| !slot.is_taken))?;
        state.slots[slot].is_taken = true;
        let highest = state.slots.iter().rposition(|slot| slot.is_taken).unwrap_or(slot);
        let Slot { number, is_doubtful, .. } = state.slots[slot];
        Some(Seat {
            slots: self,
            slot: slot as u32,
            number: number.wrapping_add(1),
            highest: highest as u32,
            is_doubtful,
        })
    }

    /// The server changed its mind about how many there should be.
    pub fn limit(&self, count: u32) {
        let mut state = self.state.lock().unwrap();
        let limit = (count as usize).clamp(1, state.slots.len());
        let has_grown = limit > state.limit;
        state.limit = limit;
        drop(state);
        if has_grown {
            self.urgent.notify_waiters();
            self.ordinary.notify_waiters();
        }
    }
}

impl Seat<'_> {
    /// The server has counted the request, so the next one has another number.
    pub fn count(&mut self) {
        self.slots.state.lock().unwrap().slots[self.slot as usize].number = self.number;
        self.number = self.number.wrapping_add(1);
        self.is_doubtful = false;
    }

    /// About to send something. If we do not get to hear of it, the slot is doubtful.
    pub fn risk(&mut self) {
        self.is_doubtful = true;
    }

    /// The server has not counted the request.
    pub fn spare(&mut self) {
        self.is_doubtful = false;
    }
}

impl Drop for Seat<'_> {
    fn drop(&mut self) {
        let mut state = self.slots.state.lock().unwrap();
        let slot = &mut state.slots[self.slot as usize];
        slot.is_taken = false;
        slot.is_doubtful = self.is_doubtful;
        drop(state);
        self.slots.urgent.notify_one();
        self.slots.ordinary.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_counted_in_each_slot() {
        let slots = Slots::new(8);
        let mut first = slots.try_take(true).unwrap();
        let mut second = slots.try_take(true).unwrap();
        assert_eq!((first.slot, first.number, first.highest), (0, 1, 0));
        assert_eq!((second.slot, second.number, second.highest), (1, 1, 1));
        first.risk();
        first.count();
        // This one got lost.
        second.risk();
        drop((first, second));
        let again = slots.try_take(true).unwrap();
        assert_eq!((again.slot, again.number, again.is_doubtful), (0, 2, false));
        // Others are used up first.
        let seats: Vec<_> = (0..6).map(|_| slots.try_take(true).unwrap()).collect();
        assert!(seats.iter().all(|seat| !seat.is_doubtful));
        let lost = slots.try_take(true).unwrap();
        assert_eq!((lost.slot, lost.number, lost.is_doubtful), (1, 1, true));
        assert!(slots.try_take(true).is_none());
    }

    #[test]
    fn transfers_leave_room_for_browsing() {
        for (count, most) in [(1, 1), (2, 2), (8, 6), (64, 60), (1000, 252)] {
            let slots = Slots::new(count);
            let seats: Vec<_> = std::iter::from_fn(|| slots.try_take(false)).collect();
            assert_eq!(seats.len(), most, "of {count}");
            assert_eq!(slots.try_take(true).is_some(), count > 2);
        }
    }

    #[tokio::test]
    async fn whoever_waits_gets_the_next_one() {
        let slots = std::sync::Arc::new(Slots::new(1));
        let seat = slots.take(false).await;
        let others: Vec<_> = (0..20)
            .map(|n| {
                let slots = slots.clone();
                tokio::spawn(async move {
                    let mut seat = slots.take(n % 2 == 0).await;
                    tokio::task::yield_now().await;
                    seat.count();
                })
            })
            .collect();
        tokio::task::yield_now().await;
        drop(seat);
        for other in others {
            other.await.unwrap();
        }
        assert_eq!(slots.try_take(true).unwrap().number, 21);

        slots.limit(100);
        assert_eq!(slots.state.lock().unwrap().limit, 1);
    }
}
