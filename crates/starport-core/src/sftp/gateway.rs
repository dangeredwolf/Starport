//! SSH servers that are only on the way to others.
//!
//! Whoever goes through the same one shares it, so that the user logs in there once. It stays connected for as
//! long as somebody is using it, or might again.

use std::{
    fmt,
    sync::{Arc, Mutex as StdMutex, PoisonError, Weak},
};

use futures_util::future::join_all;
use russh::{ChannelStream, client::Msg, keys::PublicKey};
use starport_text::text;
use tokio::sync::{Mutex, watch};

use super::{
    auth::Remembered,
    config::Settings,
    connection::{Connection, Failure, log_in, log_in_silently},
};
use crate::{Interaction, JumpHost, Result};

pub(crate) struct Gateway {
    /// What everybody who shares it calls it. They need not agree on that.
    names: StdMutex<Vec<JumpHost>>,
    settings: Settings,
    state: Mutex<State>,
    suspicions: watch::Sender<u64>,
}

#[derive(Default)]
struct State {
    /// What goes through one connection has to share its bandwidth, so there may be several.
    lanes: Vec<Arc<Connection>>,
    remembered: Remembered,
    /// Host key accepted for as long as this is around.
    trusted: Option<PublicKey>,
    /// It did not work out the last time, so what there is has to do.
    has_enough: bool,
}

impl State {
    async fn drop_dead(&mut self, suspicions: u64) {
        let working = join_all(self.lanes.iter().map(|lane| lane.still_works(suspicions))).await;
        let mut working = working.into_iter();
        self.lanes.retain(|_| working.next().unwrap_or_default());
    }
}

/// Those in use. The same settings lead to the same server.
static SHARED: StdMutex<Vec<Weak<Gateway>>> = StdMutex::new(Vec::new());

impl fmt::Debug for Gateway {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gateway").field("name", &self.name()).finish_non_exhaustive()
    }
}

/// Being the same one is what counts.
impl PartialEq for Gateway {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Gateway {
    /// `name` is how the user has asked for it.
    pub fn shared(name: JumpHost, settings: Settings) -> Arc<Self> {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        shared.retain(|gateway| gateway.strong_count() > 0);
        let known = shared.iter().filter_map(Weak::upgrade).find(|g| g.settings == settings);
        if let Some(known) = known {
            let mut names = known.names.lock().unwrap_or_else(PoisonError::into_inner);
            if !names.contains(&name) {
                names.push(name);
            }
            drop(names);
            return known;
        }
        let (state, suspicions) = Default::default();
        let names = StdMutex::new(vec![name]);
        let gateway = Arc::new(Self { names, settings, state, suspicions });
        shared.push(Arc::downgrade(&gateway));
        gateway
    }

    fn names(&self) -> Vec<JumpHost> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// One that the user has for it.
    pub fn name(&self) -> String {
        self.names().swap_remove(0).host
    }

    /// The connection to go through next, logging in if there is none. Only the first of them ever asks the user
    /// anything, but may do so again if it is lost. There are `most` of them if it takes no questions.
    pub async fn open(
        &self,
        most: usize,
        interaction: &dyn Interaction,
    ) -> Result<Arc<Connection>> {
        // Held throughout, so that nobody is asked the same thing twice at once.
        let mut state = self.state.lock().await;
        let mut watched = self.suspicions.subscribe();
        let suspicions = *watched.borrow_and_update();
        state.drop_dead(suspicions).await;

        let State { lanes, remembered, trusted, has_enough } = &mut *state;
        // Everything that goes through one holds on to it.
        let idlest = lanes.iter().min_by_key(|lane| Arc::strong_count(lane)).cloned();
        if let Some(idlest) = idlest {
            // The two are the list and this.
            let is_idle = Arc::strong_count(&idlest) == 2;
            let is_silent = !remembered.one_time_code && !remembered.sk_key;
            if is_idle || lanes.len() >= most || *has_enough || !is_silent {
                return Ok(idlest);
            }
            // With copies, as a failure here must not make anybody enter a password again.
            let (mut remembered, mut trusted) = (remembered.clone(), trusted.clone());
            let settings = &self.settings;
            let another = tokio::select! {
                another = log_in_silently(settings, &mut remembered, &mut trusted, suspicions) => another,
                // The network is not what it was a moment ago. So this would only hold up everybody else.
                _ = watched.changed() => {
                    drop(state);
                    return Box::pin(self.open(most, interaction)).await;
                }
            };
            return Ok(match another.map(Arc::new) {
                Some(another) => {
                    lanes.push(another.clone());
                    another
                }
                None => {
                    *has_enough = true;
                    idlest
                }
            });
        }

        *has_enough = false;
        // Its secrets are its own, and none of those of the server behind it.
        let own = interaction.for_jump(&self.names());
        let asked = own.as_deref().unwrap_or(interaction);
        let result = log_in(&self.settings, remembered, trusted, asked, suspicions, None).await;
        let connection = result.map(Arc::new).map_err(|failure| match failure {
            Failure::Before(error) => error,
            Failure::Here(error) => error
                .context(text!("could not get through the jump host {name}", name = self.name())),
        })?;
        lanes.push(connection.clone());
        Ok(connection)
    }

    /// Drops those connections that turn out to be dead.
    pub async fn check(&self) {
        let mut state = self.state.lock().await;
        let suspicions = *self.suspicions.borrow();
        state.drop_dead(suspicions).await;
    }

    /// Something suggested that existing connections are dead. Those are looked at before they are used again.
    pub fn suspect(&self) {
        self.suspicions.send_modify(|count| *count += 1);
        self.settings.way.suspect();
    }
}

impl Connection {
    /// Has the server connect to something else.
    pub async fn open_direct(
        &self,
        host: &str,
        port: u16,
    ) -> Result<ChannelStream<Msg>, russh::Error> {
        // Who it is for is nobody's business.
        let channel =
            self.handle.channel_open_direct_tcpip(host, port.into(), "127.0.0.1", 0).await?;
        Ok(channel.into_stream())
    }

    /// Has the server listen on one of its own ports, and returns which.
    pub async fn listen(&self, host: &str, port: u16) -> Result<u16, russh::Error> {
        let chosen = self.handle.tcpip_forward(host, port.into()).await?;
        // It only says so if it had the choice.
        Ok(if port == 0 { u16::try_from(chosen).unwrap_or_default() } else { port })
    }
}
