//! Work that may take longer than the system is willing to wait for.
//!
//! It thinks that the drive is broken if there is no answer within a few seconds. But it can be told to
//! ask again later. So the work goes on by itself, and whoever asks for the same thing again gets its
//! outcome.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use starport_client::detach;
use tokio::{sync::watch, time::Instant};

use crate::{Answer, Status, lock};

/// How long one question may take.
pub const PATIENCE: Duration = Duration::from_secs(4);
/// The system waits longer each time, but not longer than this.
const KEPT: Duration = Duration::from_secs(45);

tokio::task_local! {
    /// Until when the current question should be answered.
    pub static DEADLINE: Instant;
}

pub fn until() -> Instant {
    DEADLINE.try_with(|deadline| *deadline).unwrap_or_else(|_| Instant::now() + PATIENCE)
}

/// What is going on, by what it is about.
#[derive(Default)]
pub struct Steps(Mutex<HashMap<Vec<u8>, Step>>);

struct Step {
    outcome: watch::Receiver<Option<Answer<()>>>,
    /// Somebody was told to come back for the outcome.
    is_awaited: bool,
    done: Option<Instant>,
}

/// A name for some work, from what it does and to what.
pub fn key(what: &str, parts: &[&[u8]]) -> Vec<u8> {
    let mut key = what.as_bytes().to_vec();
    for part in parts {
        key.push(0);
        key.extend_from_slice(part);
    }
    key
}

impl Steps {
    /// Does the work, unless that is going on already.
    pub async fn run(
        self: &Arc<Self>,
        key: Vec<u8>,
        work: impl Future<Output = Answer<()>> + Send + 'static,
    ) -> Answer<()> {
        let mut outcome = self.join(&key, work);
        let answer = tokio::time::timeout_at(until(), outcome.wait_for(Option::is_some)).await;
        let answer = answer.map(|answer| answer.map(|answer| (*answer).unwrap_or(Err(Status::Io))));
        let mut all = lock(&self.0);
        match answer {
            Ok(answer) => {
                if all.get(&key).is_some_and(|step| step.outcome.same_channel(&outcome)) {
                    all.remove(&key);
                }
                // Without an answer, there is a bug in it. But others go on.
                answer.unwrap_or(Err(Status::Io))
            }
            Err(_) => {
                if let Some(step) = all.get_mut(&key) {
                    step.is_awaited = true;
                }
                Err(Status::Later)
            }
        }
    }

    /// The same, but without waiting for it.
    pub fn begin(
        self: &Arc<Self>,
        key: Vec<u8>,
        work: impl Future<Output = Answer<()>> + Send + 'static,
    ) {
        drop(self.join(&key, work));
    }

    fn join(
        self: &Arc<Self>,
        key: &[u8],
        work: impl Future<Output = Answer<()>> + Send + 'static,
    ) -> watch::Receiver<Option<Answer<()>>> {
        let mut all = lock(&self.0);
        all.retain(|_, step| step.done.is_none_or(|done| done.elapsed() < KEPT));
        if let Some(step) = all.get(key) {
            return step.outcome.clone();
        }
        let (sender, outcome) = watch::channel(None);
        let step = Step { outcome: outcome.clone(), is_awaited: false, done: None };
        all.insert(key.to_vec(), step);
        let (steps, key) = (self.clone(), key.to_vec());
        detach(async move {
            let answer = work.await;
            let mut all = lock(&steps.0);
            // Nobody else should get to hear of what was true a while ago.
            match all.get_mut(&key) {
                Some(step) if step.is_awaited => step.done = Some(Instant::now()),
                _ => drop(all.remove(&key)),
            }
            sender.send_replace(Some(answer));
        });
        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    use super::*;

    #[tokio::test]
    async fn whoever_comes_back_gets_the_outcome() {
        let (steps, count) = (Arc::<Steps>::default(), Arc::new(AtomicUsize::new(0)));
        let ask = |patience: u64| {
            let (steps, count) = (steps.clone(), count.clone());
            let deadline = Instant::now() + Duration::from_millis(patience);
            DEADLINE.scope(deadline, async move {
                let work = async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    count.fetch_add(1, SeqCst);
                    Err(Status::Exists)
                };
                steps.run(key("a", &[b"b"]), work).await
            })
        };
        assert_eq!(ask(10).await, Err(Status::Later));
        assert_eq!(ask(10).await, Err(Status::Later));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(ask(10).await, Err(Status::Exists));
        assert_eq!(count.load(SeqCst), 1);
        // From here on it is another question.
        assert_eq!(ask(2000).await, Err(Status::Exists));
        assert_eq!(count.load(SeqCst), 2);
        assert!(lock(&steps.0).is_empty());
    }

    #[tokio::test]
    async fn a_bug_is_not_the_end() {
        let steps = Arc::<Steps>::default();
        let broken = async { panic!("on purpose") };
        assert_eq!(steps.run(key("a", &[]), broken).await, Err(Status::Io));
        assert_eq!(steps.run(key("a", &[]), async { Ok(()) }).await, Ok(()));
    }
}
