//! Decides which channel of the pool an operation runs on, and who waits when all of them are busy.
//!
//! Releases wake as few waiters as possible, because more than a thousand may be waiting. That only
//! works if every wakeup goes to somebody who can use what was released, so operations with
//! different needs wait in different queues.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicUsize, Ordering},
};

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Need {
    /// An open file. Counts towards the window.
    Handle,
    /// Only a request, such as a lookup or a removal. Counts towards the window.
    Stateless,
    /// An open folder. Not held back by the window, and may share a channel with other listings.
    Listing,
}

pub(super) struct Load {
    handles: Arc<Semaphore>,
    handle_cap: AtomicUsize,
    stateless: Arc<Semaphore>,
    in_flight: AtomicUsize,
    /// Number of active streaming directory listings on this channel; file ops avoid this
    /// channel while listing is active (whenever another live channel exists) so discovery is
    /// never starved behind hundreds of file packets.
    listing: AtomicUsize,
}

impl Load {
    pub(super) fn new(handles: usize, stateless: usize) -> Self {
        Self {
            handles: Arc::new(Semaphore::new(handles)),
            handle_cap: AtomicUsize::new(handles),
            stateless: Arc::new(Semaphore::new(stateless)),
            in_flight: AtomicUsize::new(0),
            listing: AtomicUsize::new(0),
        }
    }

    /// Raises the open-handle semaphore once server `limits@openssh.com` arrives asynchronously.
    pub(super) fn upgrade_handles(&self, target: usize) -> bool {
        let mut cur = self.handle_cap.load(Ordering::Relaxed);
        while target > cur {
            match self.handle_cap.compare_exchange_weak(
                cur,
                target,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.handles.add_permits(target - cur);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
        false
    }

    pub(super) fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    fn permits(&self, need: Need) -> &Arc<Semaphore> {
        match need {
            Need::Handle | Need::Listing => &self.handles,
            Need::Stateless => &self.stateless,
        }
    }
}

pub(super) trait Channel {
    fn is_live(&self) -> bool;
    /// Whether this channel has completed protocol initialization and has an open flow-control
    /// window. Initializing channels are still usable for overflow, but ready channels are
    /// preferred so small bursts (such as `OPENDIR`) never stall waiting for `WINDOW_ADJUST`.
    fn is_ready(&self) -> bool {
        true
    }
    fn load(&self) -> &Load;
}

/// One queue for each [`Need`].
#[derive(Default)]
struct Waiters {
    handle: Notify,
    stateless: Notify,
    listing: Notify,
}

impl Waiters {
    fn queue(&self, need: Need) -> &Notify {
        match need {
            Need::Handle => &self.handle,
            Need::Stateless => &self.stateless,
            Need::Listing => &self.listing,
        }
    }

    /// There is room for one more operation in the window. Whoever is first in one queue may still
    /// lack a permit, so the other queue gets a chance too.
    fn window_has_room(&self) {
        self.handle.notify_one();
        self.stateless.notify_one();
    }
}

pub(super) struct Slots<C> {
    pub(super) channels: RwLock<Vec<Arc<C>>>,
    waiters: Waiters,
    active_ops: AtomicUsize,
    /// Adaptive concurrency cap (AIMD): starts at `max_window`, backs off after dropped
    /// connections so files complete before the next drop, and grows back on success.
    window: AtomicUsize,
    max_window: usize,
}

enum Attempt<C: Channel> {
    Acquired(Slot<C>),
    Busy,
    NoLiveChannel,
}

impl<C: Channel> Slots<C> {
    pub(super) fn new(channels: Vec<Arc<C>>, max_window: usize) -> Self {
        Self {
            channels: RwLock::new(channels),
            waiters: Waiters::default(),
            active_ops: AtomicUsize::new(0),
            window: AtomicUsize::new(max_window),
            max_window,
        }
    }

    /// Waits for a channel with room for the operation. `None` if no channel is alive.
    pub(super) async fn acquire(self: &Arc<Self>, need: Need) -> Option<Slot<C>> {
        loop {
            let notified = self.waiters.queue(need).notified();
            tokio::pin!(notified);
            // Queue up before looking. `Notify` remembers a single `notify_one` when nobody is
            // queued, so of two slots released between looking and waiting, one would be lost.
            notified.as_mut().enable();
            match self.try_acquire(need) {
                Attempt::Acquired(slot) => return Some(slot),
                Attempt::NoLiveChannel => return None,
                Attempt::Busy => notified.await,
            }
        }
    }

    /// Non-blocking attempt to acquire a slot on one specific channel (for FIFO-pinned ops).
    pub(super) fn try_acquire_on(
        self: &Arc<Self>,
        channel: &Arc<C>,
        need: Need,
    ) -> Option<Slot<C>> {
        if !channel.is_live() {
            return None;
        }
        if need != Need::Listing
            && self.active_ops.load(Ordering::Relaxed) >= self.window.load(Ordering::Relaxed)
        {
            return None;
        }
        self.occupy(channel, need)
    }

    /// Takes a slot, if there is still room on the channel. Does not look at the window.
    fn occupy(self: &Arc<Self>, channel: &Arc<C>, need: Need) -> Option<Slot<C>> {
        let load = channel.load();
        let permit = load.permits(need).clone().try_acquire_owned().ok()?;
        load.in_flight.fetch_add(1, Ordering::Relaxed);
        if need == Need::Listing {
            load.listing.fetch_add(1, Ordering::Relaxed);
        } else {
            self.active_ops.fetch_add(1, Ordering::Relaxed);
        }
        Some(Slot { channel: channel.clone(), permit: Some(permit), need, slots: self.clone() })
    }

    /// Waits for room on one specific channel, returning `None` if that channel dies.
    pub(super) async fn acquire_on(
        self: &Arc<Self>,
        channel: &Arc<C>,
        need: Need,
    ) -> Option<Slot<C>> {
        loop {
            let notified = self.waiters.queue(need).notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(slot) = self.try_acquire_on(channel, need) {
                return Some(slot);
            }
            if !channel.is_live() {
                return None;
            }
            notified.await;
        }
    }

    fn try_acquire(self: &Arc<Self>, need: Need) -> Attempt<C> {
        let is_listing = need == Need::Listing;
        if !is_listing
            && self.active_ops.load(Ordering::Relaxed) >= self.window.load(Ordering::Relaxed)
        {
            return Attempt::Busy;
        }
        let pool = self.channels.read().unwrap();
        loop {
            let avoid_listing = !is_listing
                && pool.iter().any(|ch| {
                    ch.is_live() && ch.is_ready() && ch.load().listing.load(Ordering::Relaxed) == 0
                });
            let mut has_live = false;
            let mut best: Option<(bool, usize, &Arc<C>)> = None;
            for ch in pool.iter() {
                if !ch.is_live() {
                    continue;
                }
                has_live = true;
                let load = ch.load();
                // Keep listing channels dedicated to discovery when other ready channels exist.
                if avoid_listing && load.listing.load(Ordering::Relaxed) > 0 {
                    continue;
                }
                if load.permits(need).available_permits() == 0 {
                    continue;
                }
                let key = (!ch.is_ready(), load.in_flight.load(Ordering::Relaxed));
                if best.is_none_or(|(best_init, best_load, _)| key < (best_init, best_load)) {
                    best = Some((key.0, key.1, ch));
                }
            }
            let Some((_, _, channel)) = best else {
                return if has_live { Attempt::Busy } else { Attempt::NoLiveChannel };
            };
            if let Some(slot) = self.occupy(channel, need) {
                return Attempt::Acquired(slot);
            }
            // Somebody else was faster. Look for another channel.
        }
    }
}

impl<C> Slots<C> {
    /// Everybody looks again. Needed whenever the channels in the pool change.
    pub(super) fn wake_all(&self) {
        self.waiters.handle.notify_waiters();
        self.waiters.stateless.notify_waiters();
        self.waiters.listing.notify_waiters();
    }

    pub(super) fn window(&self) -> usize {
        self.window.load(Ordering::Relaxed)
    }

    /// Backs off after a dropped connection.
    pub(super) fn shrink_window(&self) {
        let cur = self.window.load(Ordering::Relaxed);
        let active = self.active_ops.load(Ordering::Relaxed).min(cur);
        let reduced = (active / 4).max(4).min((cur / 2).max(4));
        self.window.store(reduced, Ordering::Relaxed);
    }

    pub(super) fn grow_window(&self) {
        let cur = self.window.load(Ordering::Relaxed);
        let grown = (cur + 2).min(self.max_window);
        if grown > cur
            && self
                .window
                .compare_exchange(cur, grown, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            for _ in cur..grown {
                self.waiters.window_has_room();
            }
        }
    }
}

/// Room for one operation on `channel`, until dropped.
pub(super) struct Slot<C: Channel> {
    pub(super) channel: Arc<C>,
    /// Only `None` while dropping.
    permit: Option<OwnedSemaphorePermit>,
    need: Need,
    slots: Arc<Slots<C>>,
}

impl<C: Channel> Drop for Slot<C> {
    fn drop(&mut self) {
        let load = self.channel.load();
        load.in_flight.fetch_sub(1, Ordering::Relaxed);
        if self.need == Need::Listing {
            load.listing.fetch_sub(1, Ordering::Relaxed);
        } else {
            self.slots.active_ops.fetch_sub(1, Ordering::Relaxed);
        }
        // Fields are only dropped after this function. Whoever is woken below may look right away
        // on another thread, and would go back to sleep if the permit was still taken.
        drop(self.permit.take());

        let waiters = &self.slots.waiters;
        match self.need {
            Need::Handle => {
                waiters.listing.notify_one();
                waiters.window_has_room();
            }
            Need::Stateless => waiters.window_has_room(),
            Need::Listing => {
                waiters.listing.notify_one();
                // The whole channel may be open to file operations again.
                waiters.handle.notify_waiters();
                waiters.stateless.notify_waiters();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        sync::{Barrier, atomic::AtomicBool},
        task::{Context, Wake, Waker},
        time::Duration,
    };

    use futures_util::FutureExt;

    use super::*;

    struct Fake {
        load: Load,
        dead: AtomicBool,
        ready: AtomicBool,
        /// Runs whenever somebody looks at this channel.
        on_look: Option<Box<dyn Fn() + Send + Sync>>,
    }

    impl Channel for Fake {
        fn is_live(&self) -> bool {
            if let Some(on_look) = &self.on_look {
                on_look();
            }
            !self.dead.load(Ordering::Relaxed)
        }

        fn is_ready(&self) -> bool {
            self.ready.load(Ordering::Relaxed)
        }

        fn load(&self) -> &Load {
            &self.load
        }
    }

    fn fake(handles: usize, stateless: usize) -> Arc<Fake> {
        Arc::new(Fake {
            load: Load::new(handles, stateless),
            dead: AtomicBool::new(false),
            ready: AtomicBool::new(true),
            on_look: None,
        })
    }

    fn slots(channels: Vec<Arc<Fake>>, window: usize) -> Arc<Slots<Fake>> {
        Arc::new(Slots::new(channels, window))
    }

    fn now(slots: &Arc<Slots<Fake>>, need: Need) -> Slot<Fake> {
        slots.acquire(need).now_or_never().expect("has to wait").expect("no live channel")
    }

    /// Polls once. A waiter that was not woken stays pending even if there is room by now.
    macro_rules! poll {
        ($waiter:expr) => {
            $waiter.as_mut().now_or_never().map(|slot| slot.expect("no live channel"))
        };
    }

    #[test]
    fn the_permit_is_back_before_anybody_is_woken() {
        struct Look {
            channel: Arc<Fake>,
            free: AtomicUsize,
        }
        impl Wake for Look {
            fn wake(self: Arc<Self>) {
                self.free.store(self.channel.load.handles.available_permits(), Ordering::Relaxed);
            }
        }

        for (held, waiting) in [
            (Need::Handle, Need::Handle),
            (Need::Handle, Need::Listing),
            (Need::Listing, Need::Handle),
            (Need::Listing, Need::Listing),
        ] {
            let channel = fake(1, 1);
            let slots = slots(vec![channel.clone()], 8);
            let slot = now(&slots, held);
            let look = Arc::new(Look { channel, free: AtomicUsize::new(usize::MAX) });
            let waker = Waker::from(look.clone());
            let mut waiter = pin!(slots.acquire(waiting));
            assert!(waiter.as_mut().poll_unpin(&mut Context::from_waker(&waker)).is_pending());
            drop(slot);
            assert_eq!(look.free.load(Ordering::Relaxed), 1, "{held:?} to {waiting:?}");
        }
    }

    #[test]
    fn releases_while_several_are_still_looking_are_not_lost() {
        let gate = Arc::new(Barrier::new(3));
        let looks = AtomicUsize::new(0);
        let pause = {
            let gate = gate.clone();
            move || {
                // Only the first look of both threads.
                if looks.fetch_add(1, Ordering::Relaxed) < 2 {
                    gate.wait();
                    gate.wait();
                }
            }
        };
        // Looked at after the first channel, and never has room.
        let last = Fake {
            load: Load::new(0, 0),
            dead: AtomicBool::new(false),
            ready: AtomicBool::new(true),
            on_look: Some(Box::new(pause)),
        };
        let slots = slots(vec![fake(2, 0)], 8);
        let held = [now(&slots, Need::Handle), now(&slots, Need::Handle)];
        slots.channels.write().unwrap().push(Arc::new(last));

        std::thread::scope(|scope| {
            let look = || slots.acquire(Need::Handle).now_or_never().flatten();
            let waiters = [scope.spawn(look), scope.spawn(look)];
            gate.wait(); // both have seen that the first channel is full
            drop(held);
            gate.wait();
            let acquired = waiters.map(|waiter| waiter.join().unwrap());
            assert!(acquired.iter().all(Option::is_some));
        });
    }

    #[test]
    fn a_release_reaches_whoever_can_use_it() {
        let slots = slots(vec![fake(1, 1)], 8);
        let handle = now(&slots, Need::Handle);
        let stateless = now(&slots, Need::Stateless);
        let mut wants_handle = pin!(slots.acquire(Need::Handle));
        let mut wants_stateless = pin!(slots.acquire(Need::Stateless));
        let mut wants_listing = pin!(slots.acquire(Need::Listing));
        assert!(poll!(wants_handle).is_none());
        assert!(poll!(wants_stateless).is_none());
        assert!(poll!(wants_listing).is_none());

        drop(stateless);
        assert!(poll!(wants_handle).is_none());
        assert!(poll!(wants_stateless).is_some());
        drop(handle);
        assert!(poll!(wants_listing).is_some());
    }

    #[test]
    fn a_listing_is_not_stuck_behind_files_the_window_holds_back() {
        let slots = slots(vec![fake(2, 2)], 2);
        let first = now(&slots, Need::Handle);
        let _second = now(&slots, Need::Handle);
        let mut file = pin!(slots.acquire(Need::Handle));
        let mut listing = pin!(slots.acquire(Need::Listing));
        assert!(poll!(file).is_none());
        assert!(poll!(listing).is_none());
        slots.window.store(1, Ordering::Relaxed);
        drop(first);
        assert!(poll!(file).is_none());
        assert!(poll!(listing).is_some());
    }

    #[test]
    fn room_in_the_window_reaches_every_kind_of_operation() {
        let slots = slots(vec![fake(1, 4)], 2);
        let _handle = now(&slots, Need::Handle);
        let stateless = now(&slots, Need::Stateless);
        let mut wants_handle = pin!(slots.acquire(Need::Handle));
        let mut wants_stateless = pin!(slots.acquire(Need::Stateless));
        assert!(poll!(wants_handle).is_none());
        assert!(poll!(wants_stateless).is_none());
        drop(stateless);
        assert!(poll!(wants_handle).is_none());
        assert!(poll!(wants_stateless).is_some());
    }

    #[test]
    fn a_growing_window_lets_waiters_in() {
        let slots = slots(vec![fake(8, 8)], 8);
        slots.window.store(1, Ordering::Relaxed);
        let _held = now(&slots, Need::Handle);
        let mut first = pin!(slots.acquire(Need::Handle));
        let mut second = pin!(slots.acquire(Need::Handle));
        assert!(poll!(first).is_none());
        assert!(poll!(second).is_none());
        slots.grow_window();
        let first = poll!(first);
        let second = poll!(second);
        assert!(first.is_some() && second.is_some());
    }

    #[test]
    fn the_end_of_a_listing_opens_the_channel_to_files() {
        let slots = slots(vec![fake(4, 4), fake(1, 1)], 8);
        let listing = now(&slots, Need::Listing);
        let _file = now(&slots, Need::Handle);
        let mut first = pin!(slots.acquire(Need::Handle));
        let mut second = pin!(slots.acquire(Need::Handle));
        assert!(poll!(first).is_none());
        assert!(poll!(second).is_none());
        drop(listing);
        let first = poll!(first);
        let second = poll!(second);
        assert!(first.is_some() && second.is_some());
    }

    #[test]
    fn a_cancelled_waiter_passes_its_turn_on() {
        let slots = slots(vec![fake(1, 1)], 8);
        let held = now(&slots, Need::Handle);
        let mut cancelled = Box::pin(slots.acquire(Need::Handle));
        let mut next = pin!(slots.acquire(Need::Handle));
        assert!(poll!(cancelled).is_none());
        assert!(poll!(next).is_none());
        drop(held);
        drop(cancelled);
        assert!(poll!(next).is_some());
    }

    #[test]
    fn waiters_learn_that_every_channel_died() {
        let channel = fake(1, 1);
        let slots = slots(vec![channel.clone()], 8);
        let _held = now(&slots, Need::Handle);
        let mut waiter = pin!(slots.acquire(Need::Handle));
        assert!(poll!(waiter).is_none());
        channel.dead.store(true, Ordering::Relaxed);
        slots.wake_all();
        assert!(waiter.as_mut().now_or_never().expect("still waiting").is_none());
    }

    #[test]
    fn ready_channels_are_preferred_over_initializing_ones() {
        let ready = fake(2, 2);
        let warming = fake(2, 2);
        warming.ready.store(false, Ordering::Relaxed);
        let slots = slots(vec![ready.clone(), warming.clone()], 8);
        // Both permits on the ready channel are taken before spilling to the warming one.
        let first = now(&slots, Need::Listing);
        let second = now(&slots, Need::Listing);
        assert!(Arc::ptr_eq(&first.channel, &ready));
        assert!(Arc::ptr_eq(&second.channel, &ready));
        // Overflow still reaches the initializing channel so large batches don't stall.
        let third = now(&slots, Need::Listing);
        assert!(Arc::ptr_eq(&third.channel, &warming));
        // Once the warming channel becomes ready, load balances across both.
        drop((first, second, third));
        warming.ready.store(true, Ordering::Relaxed);
        let a = now(&slots, Need::Listing);
        let b = now(&slots, Need::Listing);
        assert!(!Arc::ptr_eq(&a.channel, &b.channel));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn nobody_is_forgotten_under_contention() {
        let slots = slots(vec![fake(1, 1), fake(2, 1)], 3);
        let tasks = (0..48).map(|n| {
            let slots = slots.clone();
            tokio::spawn(async move {
                let need = [Need::Handle, Need::Stateless, Need::Listing][n % 3];
                for _ in 0..500 {
                    let slot = slots.acquire(need).await.expect("no live channel");
                    tokio::task::yield_now().await;
                    drop(slot);
                }
            })
        });
        let all = futures_util::future::try_join_all(tasks);
        tokio::time::timeout(Duration::from_secs(60), all).await.expect("deadlock").unwrap();
        assert_eq!(slots.active_ops.load(Ordering::Relaxed), 0);
    }
}
