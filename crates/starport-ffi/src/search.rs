use crate::{Cancellation, Entry, ErrorKind, RemotePath, Result, Session, run};

/// Something that was found.
#[derive(uniffi::Record)]
pub struct SearchHit {
    pub path: RemotePath,
    pub entry: Entry,
    /// Which folder it is in, for display. Begins with the name of the one that was searched.
    pub location: String,
}

/// What a search has come up with so far.
#[derive(uniffi::Record)]
pub struct SearchState {
    /// Different after each change.
    pub revision: u64,
    pub hits: Vec<SearchHit>,
    /// How many folders the server did not let us look into.
    pub missed: u32,
    /// Whether that was for lack of permission, at least for some. Sudo mode may help then.
    pub was_denied: bool,
    pub is_running: bool,
    /// There is more than anybody wants to see, so it gave up.
    pub is_partial: bool,
    /// Why it ended early.
    pub failure: Option<SearchFailure>,
}

#[derive(uniffi::Record)]
pub struct SearchFailure {
    /// Cancelled if the user has stopped it.
    pub kind: ErrorKind,
    pub message: String,
}

impl From<starport_client::SearchState> for SearchState {
    fn from(state: starport_client::SearchState) -> Self {
        let hit = |hit: &starport_client::Hit| SearchHit {
            path: hit.path.clone().into(),
            entry: Entry::from(&hit.item),
            location: hit.location.clone(),
        };
        Self {
            revision: state.revision,
            hits: state.hits.iter().map(hit).collect(),
            missed: state.missed.try_into().unwrap_or(u32::MAX),
            was_denied: state.was_denied,
            is_running: state.is_running,
            is_partial: state.is_partial,
            failure: state
                .error
                .map(|error| SearchFailure { kind: error.kind, message: error.message }),
        }
    }
}

/// Runs from the start, see `Session.search`. What it found is kept up to date until it is ended.
#[derive(uniffi::Object)]
pub struct Search(pub(crate) starport_client::Search);

#[uniffi::export]
impl Search {
    /// What there is right now.
    pub fn state(&self) -> SearchState {
        self.0.state().into()
    }

    /// The state once it is not the one with this `revision` any more. Waits for as long as it takes.
    pub async fn changed(&self, revision: u64, cancellation: &Cancellation) -> Result<SearchState> {
        let changed = self.0.changed(revision);
        run(cancellation, async move { Ok(changed.await?.into()) }).await
    }

    /// Goes on with another connection to the same server, such as one in sudo mode. If this was done, only
    /// what the server did not let us look into is left.
    pub fn go_on(&self, session: &Session) {
        self.0.go_on(&session.client());
    }

    /// Does not look any further, but keeps what was found.
    pub fn stop(&self) {
        self.0.stop();
    }

    /// Nobody is interested any more. Not for use afterwards.
    pub fn end(&self) {
        self.0.end();
    }
}
