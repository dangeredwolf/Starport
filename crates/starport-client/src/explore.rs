//! What everything that looks into many folders has in common.

use std::time::Duration;

use starport_core::{Entry, RemotePath, Result, Visit, walk};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::{Client, cancelled, caught};

/// How often there is something new to show. Each time, apps look at everything again.
const PACE: Duration = Duration::from_millis(250);
/// How long to wait for answers that nobody needs any more, as not doing so costs a connection.
const GRACE: Duration = Duration::from_secs(10);

/// Goes through `folders` and what is below them until `stop`, see [`walk`]. Every now and then there is
/// time to `publish` what was found.
pub(crate) async fn explore(
    client: &Client,
    folders: Vec<RemotePath>,
    enters: impl Fn(&Entry) -> bool + Sync,
    stop: &CancellationToken,
    visit: impl FnMut(Visit) + Send,
    mut publish: impl FnMut(),
) -> Result<()> {
    let look = async { client.note(walk(client.session(), folders, enters, stop, visit).await) };
    let overdue = async {
        stop.cancelled().await;
        tokio::time::sleep(GRACE).await;
    };
    let work = async {
        tokio::select! {
            result = caught(look) => result.and_then(|result| result),
            () = overdue => Err(cancelled()),
            () = client.closed() => Err(cancelled()),
        }
    };
    let mut pace = tokio::time::interval(PACE);
    pace.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut work = std::pin::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return result,
            _ = pace.tick() => publish(),
        }
    }
}
