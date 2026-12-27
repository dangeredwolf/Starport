//! Happy Eyeballs (RFC 8305) over the system resolver's address list.
//! The caller's deadline covers resolution, all TCP attempts and any protocol handshake.

use std::{collections::VecDeque, io, net::SocketAddr, time::Duration};

use futures_util::{StreamExt, stream::FuturesUnordered};
use starport_text::text;
use tokio::{
    net::{TcpStream, lookup_host},
    time::{Instant, sleep_until},
};

use crate::{Error, ErrorKind, Result};

const ATTEMPT_DELAY: Duration = Duration::from_millis(250);
/// Even after a refusal, leave the minimum spacing from RFC 8305 section 5.
const MIN_DELAY: Duration = Duration::from_millis(10);

pub(crate) fn unreachable(host: &str, error: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::Unreachable, text!("cannot connect to {host}: {error}"))
}

pub(crate) async fn connect(host: &str, port: u16) -> Result<TcpStream> {
    let (_, stream) = connect_with(host, port, TcpStream::connect).await?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// NFS binds a reserved source port and needs the winning address for related services.
pub(crate) async fn connect_with<T, F: Future<Output = io::Result<T>>>(
    host: &str,
    port: u16,
    dial: impl Fn(SocketAddr) -> F,
) -> Result<(SocketAddr, T)> {
    let addresses = lookup_host((host, port)).await.map_err(|e| unreachable(host, e))?;
    race(addresses, dial).await.map_err(|e| unreachable(host, e))
}

/// Keep the resolver's first choice and the order within each family.
fn interleave(addresses: impl Iterator<Item = SocketAddr>) -> impl Iterator<Item = SocketAddr> {
    let mut addresses = addresses.peekable();
    let prefer_v6 = addresses.peek().is_some_and(SocketAddr::is_ipv6);
    let (mut first, mut other): (VecDeque<_>, VecDeque<_>) =
        addresses.partition(|addr| addr.is_ipv6() == prefer_v6);
    std::iter::from_fn(move || {
        let next = first.pop_front().or_else(|| other.pop_front());
        std::mem::swap(&mut first, &mut other);
        next
    })
}

async fn race<T, F: Future<Output = io::Result<T>>>(
    addresses: impl Iterator<Item = SocketAddr>,
    dial: impl Fn(SocketAddr) -> F,
) -> io::Result<(SocketAddr, T)> {
    let mut addresses = interleave(addresses).peekable();
    let first = addresses
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, text!("it has no address")))?;
    if addresses.peek().is_none() {
        return Ok((first, dial(first).await?));
    }

    // All attempts belong to this future. Success or cancellation drops the other sockets.
    let attempt = |address| {
        let connecting = dial(address);
        async move { connecting.await.map(|stream| (address, stream)) }
    };
    let mut pending = FuturesUnordered::new();
    pending.push(attempt(first));
    let mut started = Instant::now();
    let mut delay = ATTEMPT_DELAY;
    loop {
        tokio::select! {
            biased;
            Some(result) = pending.next() => match result {
                Ok(winner) => return Ok(winner),
                Err(error) if pending.is_empty() && addresses.peek().is_none() => return Err(error),
                Err(_) => delay = MIN_DELAY,
            },
            _ = sleep_until(started + delay), if addresses.peek().is_some() => {
                pending.push(attempt(addresses.next().unwrap()));
                started = Instant::now();
                delay = ATTEMPT_DELAY;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::pending,
        net::{Ipv4Addr, Ipv6Addr},
        sync::Arc,
    };
    use tokio::time::{sleep, timeout};

    const V4: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 22);
    const V6: SocketAddr = SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 22);

    #[test]
    fn alternates_families_in_resolver_order() {
        let v4b = SocketAddr::from(([127, 0, 0, 2], 22));
        let v6b = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 2], 22));
        let order = |list: [SocketAddr; 4]| interleave(list.into_iter()).collect::<Vec<_>>();
        assert_eq!(order([V6, v6b, V4, v4b]), [V6, V4, v6b, v4b]);
        assert_eq!(order([V4, v4b, V6, v6b]), [V4, V6, v4b, v6b]);
        assert_eq!(order([V4, V6, v6b, v4b]), [V4, V6, v4b, v6b]);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_ipv6_does_not_block_ipv4() {
        let started = Instant::now();
        let active = Arc::new(());
        let (address, ()) = race([V6, V4].into_iter(), |addr| {
            let guard = active.clone();
            async move {
                let _guard = guard;
                if addr == V6 {
                    pending::<()>().await;
                }
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_eq!(address, V4);
        assert_eq!(started.elapsed(), ATTEMPT_DELAY);
        assert_eq!(Arc::strong_count(&active), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn fast_connection_never_opens_a_second_socket() {
        race([V4, V6].into_iter(), |addr| {
            assert_eq!(addr, V4);
            async { Ok(()) }
        })
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn first_attempt_can_still_win_after_the_second_starts() {
        let (winner, ()) = race([V4, V6].into_iter(), |addr| async move {
            sleep(if addr == V4 { Duration::from_millis(300) } else { ATTEMPT_DELAY }).await;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(winner, V4);
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_accelerates_the_next_attempt_and_preserves_the_last_error() {
        let started = Instant::now();
        let error = race([V6, V4].into_iter(), |addr| async move {
            let kind = if addr == V6 {
                io::ErrorKind::NetworkUnreachable
            } else {
                io::ErrorKind::ConnectionRefused
            };
            Err::<(), _>(kind.into())
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
        assert_eq!(started.elapsed(), MIN_DELAY);
    }

    #[tokio::test(start_paused = true)]
    async fn one_deadline_cancels_every_attempt() {
        let active = Arc::new(());
        let connections = race([V6, V4].into_iter(), |_| {
            let guard = active.clone();
            async move {
                let _guard = guard;
                pending::<io::Result<()>>().await
            }
        });
        assert!(timeout(Duration::from_secs(1), connections).await.is_err());
        assert_eq!(Arc::strong_count(&active), 1);
    }
}
