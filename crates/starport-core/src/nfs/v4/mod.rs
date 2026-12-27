//! NFS version 4, for servers that have nothing else.
//!
//! It is not version 3 with another number. All of it is on one port, and there are no other services to
//! ask: the server has one tree, with its shares somewhere in there. Requests can have many steps. And the
//! server remembers who has which files open, see [`client`]. What this looks like to whoever uses it is
//! the same, and so is everything in [`data`](super::data).

mod client;
mod files;
mod slots;
mod wire;

use std::{net::SocketAddr, sync::Arc};

use super::{Identity, rpc::Channel, shares::connect_to};
use crate::{ErrorKind, Result};

pub use client::Client;
pub use files::Files;

/// Finds out whether the server speaks it. Fails with `Unsupported` if not.
pub async fn find(host: &str, address: SocketAddr, identity: Identity) -> Result<Arc<Client>> {
    let channel: Channel = connect_to(host, address, &identity).await?;
    channel.check(wire::PROGRAM, wire::VERSION).await.map_err(|error| match error.kind {
        ErrorKind::Unsupported => error,
        _ => error.context(host),
    })?;
    drop(channel);
    let client = Client::new(host, address, identity);
    // Whether it lets us in.
    drop(client.connect(true).await?);
    Ok(client)
}
