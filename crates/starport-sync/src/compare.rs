use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering::Relaxed},
    time::SystemTime,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use starport_core::{Error, ErrorKind, Exchange, Result, Site};

use crate::{
    Meter, Options, Pair, Plan,
    plan::Comparison,
    scan::{Filter, Key, scan},
};

/// Finds out what is different, and what to do about it. Changes nothing on either side.
///
/// The first time, this may have to read files that both sides have, see [`Options::trusts_size`].
pub async fn compare(
    sites: [Site; 2],
    pair: &Pair,
    options: &Options,
    meter: &Arc<Meter>,
) -> Result<Plan> {
    let filter = Filter::new(&options.excludes);
    // Also makes sure that there is a server, and asks for passwords before anything else.
    let exchange = Exchange::open(sites.each_ref()).await?;
    let known = pair.load()?;
    let own = pair.files();
    let started = SystemTime::now();
    let (first, second) = tokio::try_join!(
        scan(&sites[0], &filter, &own, meter),
        scan(&sites[1], &filter, &own, meter)
    )?;
    let snapshots = [first, second];
    let comparison = Comparison { sites, snapshots, known: &known, options, started };
    comparison.check()?;
    let unclear = comparison.unclear();
    let sizes = unclear.iter().map(|(_, items)| items[0].metadata.size.unwrap_or(0));
    meter.expect(unclear.len() as u64, sizes.sum());
    meter.is_reading.store(!unclear.is_empty(), Relaxed);
    let sites = &comparison.sites;
    let read = stream::iter(unclear)
        .map(|(key, items)| {
            let exchange = &exchange;
            async move {
                meter.begin(String::from_utf8_lossy(&key).into_owned());
                let files = [0, 1].map(|at| sites[at].join(&items[at].names));
                let share = meter.share(items[0].metadata.size.unwrap_or(0));
                // Both are read, one after the other.
                let progress = |done| share.update(done);
                let known = items.each_ref().map(|item| &item.metadata);
                let same = exchange.have_same_contents(files.each_ref(), known, progress).await;
                share.finish();
                match same {
                    Err(error) if stops_everything(&error) => Err(error),
                    same => Ok::<_, Error>((key, same)),
                }
            }
        })
        .buffer_unordered(exchange.concurrency().min(8))
        .try_collect::<HashMap<Key, _>>()
        .await?;
    meter.is_reading.store(false, Relaxed);
    Ok(comparison.decide(read))
}

/// After these there is no point in going on to the next file.
pub(crate) fn stops_everything(error: &Error) -> bool {
    error.is_transient()
        || matches!(
            error.kind,
            ErrorKind::AuthenticationFailed
                | ErrorKind::Untrusted
                | ErrorKind::Cancelled
                | ErrorKind::NoSpace
        )
}
