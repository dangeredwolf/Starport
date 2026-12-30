//! Decides which credentials to offer, in which order, and when to involve the user.
//!
//! The order minimises questions, not network traffic:
//!
//! 1. whatever worked last time
//! 2. configured keys that need no passphrase right now
//! 3. everything else in the SSH agent
//! 4. configured keys that do need one, asked for only once the server says the key is welcome
//! 5. a password or challenge, only if the server offers it
//!
//! If the user has chosen a key, it is the only one that is offered, from the agent if that has it.
//!
//! A connection that drops part way is [`Step::Dropped`], never a refusal. Confusing the two is
//! how clients end up asking key users for a password.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;
use russh::{
    MethodKind, MethodSet, Signer,
    client::{AuthResult, Handle, KeyboardInteractiveAuthResponse},
    keys::{
        Certificate, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey,
        agent::{
            AgentIdentity,
            client::{AgentClient, AgentStream},
        },
        decode_secret_key,
        ssh_key::{
            self,
            encoding::{Decode, Decoder},
        },
    },
};
use starport_text::{localize, text, text_later};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    config::{Agent, ChosenKey, Settings},
    connection::{Client, ClientError},
    keys::HeldKey,
};
use crate::{
    AttemptOutcome, AuthAttempt, Error, ErrorKind, Interaction, Result, Secret, SecretRequest,
    error::deadline,
};

const STEP: Duration = Duration::from_secs(20);
/// An agent may be waiting for a fingerprint or a tap on a security key.
const AGENT_SIGNATURE: Duration = Duration::from_secs(120);
const PASSWORD_TRIES: usize = 3;

/// Survives reconnects, so nothing is asked twice in a session.
#[derive(Default, Clone)]
pub struct Remembered {
    /// Identifies the key that last got us in.
    working_key: Option<String>,
    /// Unlocked private key that last got us in: `(id, label, key)`. Used to authenticate
    /// directly on reconnects and transfer/helper connections without `none` or probe round trips.
    working_private: Option<(String, String, Arc<PrivateKey>)>,
    unlocked: HashMap<KeySource, Arc<PrivateKey>>,
    password: Option<Secret>,
    /// Logging in took an answer that will not work a second time.
    pub one_time_code: bool,
    /// Logging in used a hardware security key that may require a physical touch.
    pub sk_key: bool,
}

/// Survives reconnects within a single attempt to get in.
#[derive(Default)]
pub struct Attempt {
    refused: HashSet<String>,
    /// Keys that the server took on the current connection before it wanted more. Each counts only once.
    accepted: HashSet<String>,
    /// One of those is on a hardware security key.
    accepted_sk_key: bool,
    refused_passwords: usize,
    report: Vec<AuthAttempt>,
}

impl Attempt {
    /// Whether it makes sense to offer this key now.
    fn is_untried(&self, id: &str) -> bool {
        !self.refused.contains(id) && !self.accepted.contains(id)
    }

    /// The server took a key, but wants something else as well. That may be another key.
    fn accepted(&mut self, id: String, label: &str, public: Option<&PublicKey>) {
        self.accepted.insert(id);
        self.accepted_sk_key |= is_sk_key(public);
        self.note(label, AttemptOutcome::AcceptedMoreRequired);
    }

    fn note(&mut self, credential: impl Into<String>, outcome: AttemptOutcome) {
        let attempt = AuthAttempt { credential: credential.into(), outcome };
        if !self.report.contains(&attempt) {
            self.report.push(attempt);
        }
    }

    fn failure(&self, settings: &Settings, methods: &MethodSet) -> Error {
        let mut message = text!(
            "{hostname} didn't accept any way of logging in as {user}",
            hostname = settings.hostname,
            user = settings.user
        );
        for attempt in &self.report {
            write!(message, "\n  {attempt}").expect("memory is enough");
        }
        let offered: Vec<&str> = methods.iter().map(Into::into).collect();
        message.push_str(&text!("\n  the server allows: {offered}", offered = offered.join(", ")));
        Error::new(ErrorKind::AuthenticationFailed, message)
    }
}

pub enum Step {
    Authenticated,
    /// The connection went away. Reconnect and carry on with the same [`Attempt`].
    Dropped,
}

enum Source {
    Agent(Box<AgentIdentity>),
    Key(KeySource),
}

/// Where a private key is that we can use ourselves.
#[derive(Clone, PartialEq, Eq, Hash)]
enum KeySource {
    File(PathBuf),
    Held(HeldKey),
}

impl KeySource {
    fn label(&self) -> String {
        match self {
            Self::File(path) => display(path),
            Self::Held(key) => key.name.clone(),
        }
    }

    /// How questions display it.
    fn path(&self) -> PathBuf {
        match self {
            Self::File(path) => path.clone(),
            Self::Held(key) => PathBuf::from(&key.name),
        }
    }

    /// Stable identity for held keys, so remembered passphrases survive renames.
    fn id(&self) -> Option<String> {
        match self {
            Self::File(_) => None,
            Self::Held(key) => Some(key.id.clone()),
        }
    }

    fn read(&self) -> std::io::Result<Secret> {
        match self {
            Self::File(path) => std::fs::read_to_string(path).map(Secret::new),
            Self::Held(key) => Ok(key.text.clone()),
        }
    }

    /// The public half, if that is in a file of its own.
    fn public_file(&self) -> Option<PublicKey> {
        let Self::File(path) = self else { return None };
        let mut name = path.as_os_str().to_owned();
        name.push(".pub");
        russh::keys::load_public_key(name).ok()
    }
}

struct Candidate {
    label: String,
    /// `None` for old encrypted formats that hide even the public key.
    public: Option<PublicKey>,
    source: Source,
}

impl Candidate {
    fn id(&self) -> String {
        match (&self.public, &self.source) {
            (Some(key), Source::Agent(identity))
                if matches!(**identity, AgentIdentity::Certificate { .. }) =>
            {
                format!("cert {}", key.fingerprint(HashAlg::Sha256))
            }
            (Some(key), _) => key.fingerprint(HashAlg::Sha256).to_string(),
            (None, _) => self.label.clone(),
        }
    }
}

enum KeyResult {
    Answer(AuthResult),
    Unusable(String),
}

pub async fn authenticate(
    handle: &mut Handle<Client>,
    settings: &Settings,
    remembered: &mut Remembered,
    attempt: &mut Attempt,
    interaction: &dyn Interaction,
) -> Result<Step> {
    // This is a new connection, where the server starts over.
    attempt.accepted.clear();
    attempt.accepted_sk_key = false;
    if let Some((id, label, key)) = remembered.working_private.clone()
        && !attempt.refused.contains(&id)
    {
        return match try_direct_key(handle, settings, remembered, attempt, &id, &label, key).await?
        {
            DirectOutcome::Authenticated => Ok(Step::Authenticated),
            DirectOutcome::Dropped => Ok(Step::Dropped),
            DirectOutcome::Partial(methods) | DirectOutcome::Continue(methods) => {
                authenticate_with_methods(
                    handle,
                    settings,
                    remembered,
                    attempt,
                    interaction,
                    methods,
                    None,
                )
                .await
            }
        };
    }

    // Gather key candidates before sending "none" so we can skip the extra "none" round trip
    // whenever we already have a key to offer. Keep any candidate-discovery notes provisional
    // until we know the server actually offers publickey authentication.
    let mut probe_attempt = Attempt::default();
    let mut agent = connect_agent(settings, &mut probe_attempt).await;
    let candidates = candidates(settings, remembered, &mut probe_attempt, agent.as_mut()).await;

    let eligible_count = candidates.iter().filter(|c| !attempt.refused.contains(&c.id())).count();
    let first_eligible = candidates
        .iter()
        .position(|c| !attempt.refused.contains(&c.id()) && c.public.is_some());

    // When there is a single unambiguous unlocked local key, sign and send it directly on the
    // first auth request, saving both the "none" and unsigned-probe round trips.
    if eligible_count == 1
        && let Some(idx) = first_eligible
        && let Source::Key(source) = &candidates[idx].source
        && let Some(key) = unlock_local_if_ready(remembered, source)
    {
        let candidate = &candidates[idx];
        let id = candidate.id();
        let sk_key = is_sk_key(candidate.public.as_ref());
        match try_direct_key(handle, settings, remembered, attempt, &id, &candidate.label, key.clone())
            .await?
        {
            DirectOutcome::Authenticated => {
                remembered.working_key = Some(id.clone());
                remembered.working_private = Some((id, candidate.label.clone(), key));
                remembered.sk_key = sk_key;
                return Ok(Step::Authenticated);
            }
            DirectOutcome::Dropped => return Ok(Step::Dropped),
            DirectOutcome::Partial(methods) => {
                if methods.contains(&MethodKind::PublicKey) {
                    merge_notes(attempt, &probe_attempt);
                }
                return authenticate_with_methods(
                    handle,
                    settings,
                    remembered,
                    attempt,
                    interaction,
                    methods,
                    Some((agent, candidates)),
                )
                .await;
            }
            DirectOutcome::Continue(methods) => {
                if methods.contains(&MethodKind::PublicKey) {
                    merge_notes(attempt, &probe_attempt);
                }
                return continue_after_methods(
                    handle,
                    settings,
                    remembered,
                    attempt,
                    interaction,
                    methods,
                    Some((agent, candidates)),
                )
                .await;
            }
        }
    }

    // With one or more ready key candidates (including agent keys or encrypted keys with a known
    // public half), offer the first one directly instead of burning a round trip on "none":
    // `offer_key` starts with an unsigned probe (which costs 0 failed tries on OpenSSH) and
    // still learns `remaining_methods` on refusal.
    if let Some(first_idx) = first_eligible {
        let mut iter = candidates.into_iter().enumerate();
        // Skip any earlier candidates that were already refused or have no public half yet,
        // keeping the full list around for any remaining publickey attempts if allowed.
        let mut remaining = Vec::new();
        let mut first = None;
        for (i, c) in &mut iter {
            if i == first_idx {
                first = Some(c);
                break;
            }
            remaining.push(c);
        }
        remaining.extend(iter.map(|(_, c)| c));
        if let Some(candidate) = first {
            let id = candidate.id();
            let result =
                offer_key(handle, settings, remembered, agent.as_mut(), &candidate, interaction)
                    .await?;
            match result {
                KeyResult::Unusable(reason) => {
                    probe_attempt.refused.insert(id);
                    probe_attempt.note(candidate.label, AttemptOutcome::Unusable(reason));
                    if handle.is_closed() {
                        return Ok(Step::Dropped);
                    }
                    // Fall back to `none` below so we learn `remaining_methods`.
                }
                KeyResult::Answer(AuthResult::Success) => {
                    remember_key_success(remembered, attempt, &candidate, id);
                    return Ok(Step::Authenticated);
                }
                KeyResult::Answer(AuthResult::Failure { remaining_methods, partial_success }) => {
                    if !partial_success && dropped(handle, &remaining_methods).await {
                        if hung_up_over_failures(handle).await {
                            attempt.refused.insert(id);
                            attempt.note(candidate.label, AttemptOutcome::Refused);
                        }
                        return Ok(Step::Dropped);
                    }
                    if partial_success {
                        if remaining_methods.contains(&MethodKind::PublicKey) {
                            merge_notes(attempt, &probe_attempt);
                        }
                        attempt.accepted(id, &candidate.label, candidate.public.as_ref());
                        return authenticate_with_methods(
                            handle,
                            settings,
                            remembered,
                            attempt,
                            interaction,
                            remaining_methods,
                            Some((agent, remaining)),
                        )
                        .await;
                    }
                    if remaining_methods.contains(&MethodKind::PublicKey) {
                        merge_notes(attempt, &probe_attempt);
                        attempt.refused.insert(id);
                        attempt.note(candidate.label, AttemptOutcome::Refused);
                    }
                    return continue_after_methods(
                        handle,
                        settings,
                        remembered,
                        attempt,
                        interaction,
                        remaining_methods,
                        Some((agent, remaining)),
                    )
                    .await;
                }
            }
        }
    }

    // Asking for "none" is how a client learns which methods the server offers.
    let answer = deadline(STEP, text_later!("logging in"), async {
        Ok(handle.authenticate_none(&settings.user).await)
    })
    .await?;
    let methods = match answer {
        Ok(AuthResult::Success) => return Ok(Step::Authenticated),
        Ok(AuthResult::Failure { remaining_methods, .. }) => remaining_methods,
        Err(_) => return Ok(Step::Dropped),
    };
    if dropped(handle, &methods).await {
        return Ok(Step::Dropped);
    }
    if methods.contains(&MethodKind::PublicKey) {
        merge_notes(attempt, &probe_attempt);
    }
    authenticate_with_methods(handle, settings, remembered, attempt, interaction, methods, None)
        .await
}

enum DirectOutcome {
    Authenticated,
    Dropped,
    Partial(MethodSet),
    Continue(MethodSet),
}

async fn try_direct_key(
    handle: &mut Handle<Client>,
    settings: &Settings,
    remembered: &mut Remembered,
    attempt: &mut Attempt,
    id: &str,
    label: &str,
    key: Arc<PrivateKey>,
) -> Result<DirectOutcome> {
    let hash = rsa_hash(handle, Some(key.public_key())).await?;
    let direct = PrivateKeyWithHashAlg::new(key.clone(), hash);
    let answer = deadline(STEP, text_later!("logging in with a key"), async {
        Ok(handle.authenticate_publickey_direct(&settings.user, direct).await)
    })
    .await?;
    match answer {
        Ok(AuthResult::Success) => Ok(DirectOutcome::Authenticated),
        Ok(AuthResult::Failure { remaining_methods, partial_success }) => {
            if !partial_success && dropped(handle, &remaining_methods).await {
                if hung_up_over_failures(handle).await {
                    remembered.working_private = None;
                    attempt.refused.insert(id.to_owned());
                    attempt.note(label, AttemptOutcome::Refused);
                }
                return Ok(DirectOutcome::Dropped);
            }
            if partial_success {
                attempt.accepted(id.to_owned(), label, Some(key.public_key()));
                return Ok(DirectOutcome::Partial(remaining_methods));
            }
            remembered.working_private = None;
            if remaining_methods.contains(&MethodKind::PublicKey) {
                attempt.refused.insert(id.to_owned());
                attempt.note(label, AttemptOutcome::Refused);
            }
            Ok(DirectOutcome::Continue(remaining_methods))
        }
        Err(_) => Ok(DirectOutcome::Dropped),
    }
}

async fn continue_after_methods(
    handle: &mut Handle<Client>,
    settings: &Settings,
    remembered: &mut Remembered,
    attempt: &mut Attempt,
    interaction: &dyn Interaction,
    methods: MethodSet,
    prepared: Option<(Option<AgentConnection>, Vec<Candidate>)>,
) -> Result<Step> {
    if methods.contains(&MethodKind::None) {
        let answer = deadline(STEP, text_later!("logging in"), async {
            Ok(handle.authenticate_none(&settings.user).await)
        })
        .await?;
        match answer {
            Ok(AuthResult::Success) => return Ok(Step::Authenticated),
            Ok(AuthResult::Failure { remaining_methods, .. }) => {
                if dropped(handle, &remaining_methods).await {
                    return Ok(Step::Dropped);
                }
                return authenticate_with_methods(
                    handle,
                    settings,
                    remembered,
                    attempt,
                    interaction,
                    remaining_methods,
                    prepared,
                )
                .await;
            }
            Err(_) => return Ok(Step::Dropped),
        }
    }
    authenticate_with_methods(handle, settings, remembered, attempt, interaction, methods, prepared)
        .await
}

async fn authenticate_with_methods(
    handle: &mut Handle<Client>,
    settings: &Settings,
    remembered: &mut Remembered,
    attempt: &mut Attempt,
    interaction: &dyn Interaction,
    mut methods: MethodSet,
    prepared: Option<(Option<AgentConnection>, Vec<Candidate>)>,
) -> Result<Step> {
    if methods.contains(&MethodKind::PublicKey) {
        let (mut agent, candidates) = match prepared {
            Some(prepared) => prepared,
            None => {
                let mut agent = connect_agent(settings, attempt).await;
                let candidates = candidates(settings, remembered, attempt, agent.as_mut()).await;
                (agent, candidates)
            }
        };
        for candidate in candidates {
            let id = candidate.id();
            if !attempt.is_untried(&id) {
                continue;
            }
            let result =
                offer_key(handle, settings, remembered, agent.as_mut(), &candidate, interaction)
                    .await?;
            match result {
                KeyResult::Unusable(reason) => {
                    attempt.refused.insert(id);
                    attempt.note(candidate.label, AttemptOutcome::Unusable(reason));
                    if handle.is_closed() {
                        return Ok(Step::Dropped);
                    }
                }
                KeyResult::Answer(AuthResult::Success) => {
                    remember_key_success(remembered, attempt, &candidate, id);
                    return Ok(Step::Authenticated);
                }
                KeyResult::Answer(AuthResult::Failure { remaining_methods, partial_success }) => {
                    if !partial_success && dropped(handle, &remaining_methods).await {
                        // OpenSSH hangs up instead of answering when a key was one too many. That
                        // key was refused. In any other case we do not know, so it stays eligible.
                        if hung_up_over_failures(handle).await {
                            attempt.refused.insert(id);
                            attempt.note(candidate.label, AttemptOutcome::Refused);
                        }
                        return Ok(Step::Dropped);
                    }
                    methods = remaining_methods;
                    if partial_success {
                        attempt.accepted(id, &candidate.label, candidate.public.as_ref());
                    } else {
                        attempt.refused.insert(id);
                        attempt.note(candidate.label, AttemptOutcome::Refused);
                    }
                    if !methods.contains(&MethodKind::PublicKey) {
                        break;
                    }
                }
            }
        }
    }

    remaining_auth(handle, settings, remembered, attempt, interaction, methods).await
}

fn merge_notes(target: &mut Attempt, from: &Attempt) {
    target.refused.extend(from.refused.iter().cloned());
    for entry in &from.report {
        target.note(entry.credential.clone(), entry.outcome.clone());
    }
}

fn unlock_local_if_ready(remembered: &mut Remembered, source: &KeySource) -> Option<Arc<PrivateKey>> {
    if let Some(key) = remembered.unlocked.get(source) {
        return Some(key.clone());
    }
    match try_unlock_without_prompt(source) {
        UnpromptedKey::Ready(key) => {
            remembered.unlocked.insert(source.clone(), key.clone());
            Some(key)
        }
        UnpromptedKey::Encrypted(_) | UnpromptedKey::Unusable(_) => None,
    }
}

fn is_sk_key(public: Option<&PublicKey>) -> bool {
    public.is_some_and(|key| {
        matches!(
            key.algorithm(),
            russh::keys::Algorithm::SkEd25519 | russh::keys::Algorithm::SkEcdsaSha2NistP256
        )
    })
}

fn remember_key_success(
    remembered: &mut Remembered,
    attempt: &Attempt,
    candidate: &Candidate,
    id: String,
) {
    remembered.working_key = Some(id.clone());
    remembered.working_private = match &candidate.source {
        Source::Key(source) => remembered
            .unlocked
            .get(source)
            .cloned()
            .map(|key| (id, candidate.label.clone(), key)),
        Source::Agent(_) => None,
    };
    remembered.sk_key = attempt.accepted_sk_key || is_sk_key(candidate.public.as_ref());
}

async fn remaining_auth(
    handle: &mut Handle<Client>,
    settings: &Settings,
    remembered: &mut Remembered,
    attempt: &mut Attempt,
    interaction: &dyn Interaction,
    methods: MethodSet,
) -> Result<Step> {
    if methods.contains(&MethodKind::Password) {
        password(handle, settings, remembered, attempt, interaction, methods).await
    } else if methods.contains(&MethodKind::KeyboardInteractive) {
        challenge(handle, settings, remembered, attempt, interaction, methods).await
    } else {
        Err(attempt.failure(settings, &methods))
    }
}

/// russh reports a closed connection as a refusal that leaves no methods to try.
async fn dropped(handle: &Handle<Client>, remaining: &MethodSet) -> bool {
    if !remaining.is_empty() {
        return false;
    }
    for _ in 0..20 {
        if handle.is_closed() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

async fn hung_up_over_failures(handle: &mut Handle<Client>) -> bool {
    // The session has ended (see `dropped`), so this resolves at once.
    matches!(
        tokio::time::timeout(Duration::from_secs(1), handle).await,
        Ok(Err(ClientError::Disconnected(reason)))
            if reason.to_lowercase().contains("too many authentication failures")
    )
}

type AgentConnection = AgentClient<Box<dyn AgentStream + Send + Unpin>>;

#[cfg(unix)]
async fn open_agent(agent: &Agent) -> Result<Option<AgentConnection>, russh::keys::Error> {
    match agent {
        Agent::None => Ok(None),
        Agent::Socket(path) => AgentClient::connect_uds(path).await.map(|a| Some(a.dynamic())),
    }
}

#[cfg(windows)]
async fn open_agent(agent: &Agent) -> Result<Option<AgentConnection>, russh::keys::Error> {
    // Password managers that stand in for the agent use this as well.
    const OPENSSH: &str = r"\\.\pipe\openssh-ssh-agent";
    match agent {
        Agent::None => Ok(None),
        Agent::Socket(path) => {
            AgentClient::connect_named_pipe(path).await.map(|a| Some(a.dynamic()))
        }
        Agent::Running => match AgentClient::connect_named_pipe(OPENSSH).await {
            Ok(agent) => Ok(Some(agent.dynamic())),
            // Windows comes with it switched off, so this is nothing to complain about.
            Err(russh::keys::Error::IO(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(AgentClient::connect_pageant().await.ok().map(AgentClient::dynamic))
            }
            Err(error) => Err(error),
        },
    }
}

async fn connect_agent(settings: &Settings, attempt: &mut Attempt) -> Option<AgentConnection> {
    let connect = open_agent(&settings.agent);
    let reason = match tokio::time::timeout(Duration::from_secs(5), connect).await {
        Ok(Ok(agent)) => return agent,
        Ok(Err(error)) => text!("not reachable ({error})"),
        Err(_) => text!("didn't respond"),
    };
    attempt.note(text!("SSH agent"), AttemptOutcome::Unusable(reason));
    None
}

async fn candidates(
    settings: &Settings,
    remembered: &Remembered,
    attempt: &mut Attempt,
    agent: Option<&mut AgentConnection>,
) -> Vec<Candidate> {
    let mut identities = match agent {
        None => vec![],
        // Generous, because a locked agent may ask to be unlocked first.
        Some(agent) => match tokio::time::timeout(AGENT_SIGNATURE, agent_identities(agent)).await {
            Ok(Ok(identities)) => identities,
            Ok(Err(error)) => {
                attempt
                    .note(text!("SSH agent"), AttemptOutcome::Unusable(text!("failed ({error})")));
                vec![]
            }
            Err(_) => {
                attempt.note(text!("SSH agent"), AttemptOutcome::Unusable(text!("didn't respond")));
                vec![]
            }
        },
    };

    let mut ready = Vec::new();
    let mut locked = Vec::new();
    let held = settings.held_keys.keys().into_iter();
    let keys: Vec<KeySource> = match &settings.chosen_key {
        None => {
            let files = settings.identity_files.iter().cloned().map(KeySource::File);
            files.chain(held.map(KeySource::Held)).collect()
        }
        Some(ChosenKey::File(path)) => vec![KeySource::File(path.clone())],
        Some(ChosenKey::Held(id)) => {
            let found = held.filter(|key| key.id == *id).map(KeySource::Held).collect::<Vec<_>>();
            if found.is_empty() {
                let reason = text!("is no longer on this device");
                attempt.note(
                    text!("the key chosen for this server"),
                    AttemptOutcome::Unusable(reason),
                );
            }
            found
        }
    };
    for key in keys {
        let label = key.label();
        let (public, encrypted) = match inspect_key(&key) {
            Ok(Some(key)) => key,
            Ok(None) => {
                // Those in the configuration are often just the defaults, but this one was meant.
                if settings.chosen_key.is_some() {
                    attempt.note(label, AttemptOutcome::Unusable(text!("there is no such file")));
                }
                continue;
            }
            Err(reason) => {
                attempt.note(label, AttemptOutcome::Unusable(reason));
                continue;
            }
        };
        // Prefer the agent's copy: it never needs a passphrase.
        let mut from_agent = Vec::new();
        if let Some(public) = &public {
            identities.retain(|identity| {
                let same = agent_key(identity).key_data() == public.key_data();
                if same {
                    from_agent.push(identity.clone());
                }
                !same
            });
        }
        if !from_agent.is_empty() {
            ready.extend(from_agent.into_iter().map(|identity| Candidate {
                label: text!("{label} (SSH agent)"),
                public: Some(agent_key(&identity)),
                source: Source::Agent(Box::new(identity)),
            }));
            continue;
        }
        let is_locked = encrypted && !remembered.unlocked.contains_key(&key);
        let candidate = Candidate { label, public, source: Source::Key(key) };
        match is_locked {
            true => locked.push(candidate),
            false => ready.push(candidate),
        }
    }
    if !settings.identities_only && settings.chosen_key.is_none() {
        ready.extend(identities.into_iter().map(|identity| Candidate {
            label: agent_label(&identity),
            public: Some(agent_key(&identity)),
            source: Source::Agent(Box::new(identity)),
        }));
    }
    // Keys we can offer without unlocking come before those that hide their public half.
    locked.sort_by_key(|candidate| candidate.public.is_none());
    ready.extend(locked);

    if let Some(working) = &remembered.working_key {
        ready.sort_by_key(|candidate| candidate.id() != *working);
    }
    ready
}

/// russh can do this too, but takes ML-DSA certificates, which end in `-cert` alone, for a kind of key that
/// it does not know. A single one of those makes it fail, and with it all other keys are lost.
async fn agent_identities(agent: &mut AgentConnection) -> std::io::Result<Vec<AgentIdentity>> {
    const REQUEST: [u8; 5] = [0, 0, 0, 1, 11]; // SSH_AGENTC_REQUEST_IDENTITIES
    const LONGEST_ANSWER: u32 = 256 * 1024; // like OpenSSH
    let nothing: Box<dyn AgentStream + Send + Unpin> = Box::new(tokio::io::empty());
    let mut stream = std::mem::replace(agent, AgentClient::connect(nothing)).into_inner();
    stream.write_all(&REQUEST).await?;
    stream.flush().await?;
    let length = stream.read_u32().await?;
    if length > LONGEST_ANSWER {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut answer = vec![0; length as usize];
    stream.read_exact(&mut answer).await?;
    *agent = AgentClient::connect(stream);
    parse_identities(&answer)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Leaves out what this version cannot make sense of.
fn parse_identities(answer: &[u8]) -> Result<Vec<AgentIdentity>, ssh_key::Error> {
    // SSH_AGENT_IDENTITIES_ANSWER. Anything else means that there are none.
    let Some((12, rest)) = answer.split_first() else { return Ok(vec![]) };
    let mut reader = Decoder::new(rest)?;
    let mut identities = Vec::new();
    for _ in 0..u32::decode(&mut reader)? {
        let blob = Vec::<u8>::decode(&mut reader)?;
        let comment = Vec::<u8>::decode(&mut reader)?;
        let comment = String::from_utf8_lossy(&comment).into_owned();
        if let Ok(certificate) = Certificate::from_bytes(&blob) {
            identities.push(AgentIdentity::Certificate { certificate, comment });
        } else {
            match PublicKey::from_bytes(&blob) {
                Ok(key) => identities.push(AgentIdentity::PublicKey { key, comment }),
                Err(error) => tracing::debug!(%error, "unknown kind of key in the ssh agent"),
            }
        }
    }
    Ok(identities)
}

fn agent_key(identity: &AgentIdentity) -> PublicKey {
    match identity {
        AgentIdentity::PublicKey { key, .. } => key.clone(),
        AgentIdentity::Certificate { certificate, .. } => certificate.public_key().clone().into(),
    }
}

fn agent_label(identity: &AgentIdentity) -> String {
    let (AgentIdentity::PublicKey { comment, .. } | AgentIdentity::Certificate { comment, .. }) =
        identity;
    match comment.trim() {
        "" => text!(
            "{fingerprint} (SSH agent)",
            fingerprint = agent_key(identity).fingerprint(HashAlg::Sha256)
        ),
        comment => text!("{comment} (SSH agent)"),
    }
}

fn display(path: &Path) -> String {
    match std::env::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_owned)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// The public half, and whether the private half needs a passphrase. `None` if there is no file.
fn inspect_key(source: &KeySource) -> Result<Option<(Option<PublicKey>, bool)>, String> {
    let text = match source.read() {
        Ok(text) => text,
        // Common with agents that keep the private key to themselves.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(source.public_file().map(|key| (Some(key), false)));
        }
        Err(error) => return Err(text!("cannot be read ({error})")),
    };
    if let Ok(key) = PrivateKey::from_openssh(text.as_str()) {
        return Ok(Some((Some(key.public_key().clone()), key.is_encrypted())));
    }
    if let Ok(key) = PublicKey::from_openssh(&text) {
        return Ok(Some((Some(key), false)));
    }
    match decode_secret_key(&text, None) {
        Ok(key) => Ok(Some((Some(key.public_key().clone()), false))),
        Err(russh::keys::Error::KeyIsEncrypted) => Ok(Some((source.public_file(), true))),
        Err(error) => Err(text!("is not a usable private key ({error})")),
    }
}

/// Stops at the point where the server has accepted the key and wants proof.
struct Probe;

enum ProbeStopped {
    Welcome,
    Gone,
}

impl From<russh::SendError> for ProbeStopped {
    fn from(_: russh::SendError) -> Self {
        Self::Gone
    }
}

impl Signer for Probe {
    type Error = ProbeStopped;

    async fn auth_sign(
        &mut self,
        _: &AgentIdentity,
        _: Option<HashAlg>,
        _: Vec<u8>,
    ) -> Result<Vec<u8>, ProbeStopped> {
        Err(ProbeStopped::Welcome)
    }
}

/// What russh itself answers when the connection has closed.
fn gone() -> AuthResult {
    AuthResult::Failure { remaining_methods: MethodSet::empty(), partial_success: false }
}

async fn rsa_hash(handle: &Handle<Client>, public: Option<&PublicKey>) -> Result<Option<HashAlg>> {
    match public {
        Some(key) if !key.algorithm().is_rsa() => Ok(None),
        _ => Ok(deadline(STEP, text_later!("logging in"), async {
            Ok(handle.best_supported_rsa_hash().await)
        })
        .await?
        .ok()
        .flatten()
        .unwrap_or(Some(HashAlg::Sha512))),
    }
}

async fn offer_key(
    handle: &mut Handle<Client>,
    settings: &Settings,
    remembered: &mut Remembered,
    agent: Option<&mut AgentConnection>,
    candidate: &Candidate,
    interaction: &dyn Interaction,
) -> Result<KeyResult> {
    let user = &settings.user;
    let hash = rsa_hash(handle, candidate.public.as_ref()).await?;

    match &candidate.source {
        Source::Agent(identity) => {
            // `authenticate_publickey_with` / `authenticate_certificate_with` already send an
            // unsigned probe and only ask the agent to sign once the server accepts the key.
            let offer = match &**identity {
                AgentIdentity::Certificate { certificate, .. } => {
                    AgentOffer::Certificate(certificate)
                }
                AgentIdentity::PublicKey { key, .. } => AgentOffer::Key(key),
            };
            sign_with_agent(handle, user, hash, agent, offer).await
        }
        Source::Key(source) => {
            // Unlock without prompting when possible so we never probe twice.
            let unlocked = match remembered.unlocked.get(source) {
                Some(key) => Some(key.clone()),
                None => match try_unlock_without_prompt(source) {
                    UnpromptedKey::Ready(key) => {
                        remembered.unlocked.insert(source.clone(), key.clone());
                        Some(key)
                    }
                    UnpromptedKey::Encrypted(_) => None,
                    UnpromptedKey::Unusable(reason) => return Ok(KeyResult::Unusable(reason)),
                },
            };
            let (key, probed) = match unlocked {
                Some(key) => (key, false),
                None => {
                    if let Some(public) = &candidate.public {
                        let probe = deadline(STEP, text_later!("checking a key"), async {
                            Ok(handle
                                .authenticate_publickey_with(user, public.clone(), hash, &mut Probe)
                                .await)
                        })
                        .await?;
                        match probe {
                            Ok(answer) => return Ok(KeyResult::Answer(answer)),
                            Err(ProbeStopped::Gone) => return Ok(KeyResult::Answer(gone())),
                            Err(ProbeStopped::Welcome) => {}
                        }
                    }
                    match unlock(source, interaction).await? {
                        Ok(key) => {
                            remembered.unlocked.insert(source.clone(), key.clone());
                            (key, candidate.public.is_some())
                        }
                        Err(reason) => return Ok(KeyResult::Unusable(reason)),
                    }
                }
            };
            let key = PrivateKeyWithHashAlg::new(key, hash);
            let answer = deadline(STEP, text_later!("logging in with a key"), async {
                Ok(if probed {
                    handle.authenticate_publickey_direct(user, key).await
                } else {
                    handle.authenticate_publickey(user, key).await
                })
            })
            .await?;
            Ok(KeyResult::Answer(answer.unwrap_or_else(|_| gone())))
        }
    }
}

enum UnpromptedKey {
    Ready(Arc<PrivateKey>),
    /// What was read, for whoever goes on to ask for the passphrase.
    Encrypted(Secret),
    Unusable(String),
}

fn try_unlock_without_prompt(source: &KeySource) -> UnpromptedKey {
    const ONLY_PUBLIC: &str =
        text_later!("only the public key is here, and the SSH agent does not have it");
    let text = match source.read() {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return UnpromptedKey::Unusable(localize(ONLY_PUBLIC).to_owned());
        }
        Err(error) => return UnpromptedKey::Unusable(text!("cannot be used ({error})")),
    };
    match decode_secret_key(&text, None) {
        Ok(key) => UnpromptedKey::Ready(Arc::new(key)),
        Err(russh::keys::Error::KeyIsEncrypted) => UnpromptedKey::Encrypted(text),
        // The public half was chosen, and there is no private one next to it.
        Err(_) if PublicKey::from_openssh(&text).is_ok() => {
            UnpromptedKey::Unusable(localize(ONLY_PUBLIC).to_owned())
        }
        Err(error) => UnpromptedKey::Unusable(text!("cannot be used ({error})")),
    }
}

enum AgentOffer<'a> {
    Key(&'a PublicKey),
    Certificate(&'a Certificate),
}

async fn sign_with_agent(
    handle: &mut Handle<Client>,
    user: &str,
    hash: Option<HashAlg>,
    agent: Option<&mut AgentConnection>,
    offer: AgentOffer<'_>,
) -> Result<KeyResult> {
    let Some(agent) = agent else {
        return Ok(KeyResult::Unusable(text!("the SSH agent went away")));
    };
    let answer = deadline(AGENT_SIGNATURE, text_later!("waiting for the SSH agent"), async {
        Ok(match offer {
            AgentOffer::Key(key) => {
                handle.authenticate_publickey_with(user, key.clone(), hash, agent).await
            }
            AgentOffer::Certificate(certificate) => {
                handle.authenticate_certificate_with(user, certificate.clone(), hash, agent).await
            }
        })
    })
    .await?;
    Ok(match answer {
        Ok(answer) => KeyResult::Answer(answer),
        Err(russh::AgentAuthError::Send(_)) => KeyResult::Answer(gone()),
        Err(russh::AgentAuthError::Key(error)) => {
            KeyResult::Unusable(text!("the SSH agent would not sign with it ({error})"))
        }
    })
}

/// The inner error is a reason to move on to the next key.
async fn unlock(
    source: &KeySource,
    interaction: &dyn Interaction,
) -> Result<Result<Arc<PrivateKey>, String>> {
    let text = match try_unlock_without_prompt(source) {
        UnpromptedKey::Ready(key) => return Ok(Ok(key)),
        UnpromptedKey::Encrypted(text) => text,
        UnpromptedKey::Unusable(reason) => return Ok(Err(reason)),
    };
    for retry in [false, true, true] {
        let request = SecretRequest::KeyPassphrase { path: source.path(), id: source.id(), retry };
        let passphrase = interaction.secret(request).await.ok_or_else(cancelled)?;
        // Deriving the key is deliberately slow, so keep it off the async threads.
        let text = text.clone();
        let key = tokio::task::spawn_blocking(move || decode_secret_key(&text, Some(&passphrase)))
            .await
            .map_err(|error| Error::new(ErrorKind::LocalIo, error.to_string()))?;
        if let Ok(key) = key {
            return Ok(Ok(Arc::new(key)));
        }
    }
    Ok(Err(text!("the passphrase was wrong")))
}

fn cancelled() -> Error {
    Error::new(ErrorKind::Cancelled, "cancelled")
}

/// For a connection that went away after sending a password. If that was because the password was one
/// failure too many, it must not be sent again: enough of these can lock the account.
async fn password_dropped(
    handle: &mut Handle<Client>,
    settings: &Settings,
    remembered: &mut Remembered,
    attempt: &mut Attempt,
    methods: &MethodSet,
) -> Result<Step> {
    if hung_up_over_failures(handle).await {
        remembered.password = None;
        attempt.refused_passwords += 1;
        if attempt.refused_passwords >= PASSWORD_TRIES {
            attempt.note(text!("password"), AttemptOutcome::Refused);
            return Err(attempt.failure(settings, methods));
        }
    }
    Ok(Step::Dropped)
}

async fn password(
    handle: &mut Handle<Client>,
    settings: &Settings,
    remembered: &mut Remembered,
    attempt: &mut Attempt,
    interaction: &dyn Interaction,
    mut methods: MethodSet,
) -> Result<Step> {
    let mut retry = attempt.refused_passwords > 0;
    for _ in 0..PASSWORD_TRIES {
        let secret = match remembered.password.clone() {
            Some(secret) => secret,
            None => interaction
                .secret(SecretRequest::Password {
                    user: settings.user.clone(),
                    host: settings.hostname.clone(),
                    port: settings.port,
                    attempts: attempt.report.clone(),
                    retry,
                })
                .await
                .ok_or_else(cancelled)?,
        };
        // Kept before trying it: if the server hung up while the user was typing, the reconnect
        // must not ask again.
        remembered.password = Some(secret.clone());
        let answer = deadline(STEP, text_later!("logging in with a password"), async {
            Ok(handle.authenticate_password(&settings.user, secret.as_str()).await)
        })
        .await?
        .unwrap_or_else(|_| gone());
        match answer {
            AuthResult::Success => return Ok(Step::Authenticated),
            AuthResult::Failure { remaining_methods, partial_success } => {
                if !partial_success && dropped(handle, &remaining_methods).await {
                    return password_dropped(handle, settings, remembered, attempt, &methods).await;
                }
                methods = remaining_methods;
                if partial_success {
                    attempt.note(text!("password"), AttemptOutcome::AcceptedMoreRequired);
                    methods.remove(MethodKind::Password);
                    return after_password(
                        handle,
                        settings,
                        remembered,
                        attempt,
                        interaction,
                        methods,
                    )
                    .await;
                }
                remembered.password = None;
                retry = true;
                if !methods.contains(&MethodKind::Password) {
                    break;
                }
            }
        }
    }
    attempt.note(text!("password"), AttemptOutcome::Refused);
    Err(attempt.failure(settings, &methods))
}

/// The server wants something else as well. Each key counts only once, so this comes to an end.
fn after_password<'a>(
    handle: &'a mut Handle<Client>,
    settings: &'a Settings,
    remembered: &'a mut Remembered,
    attempt: &'a mut Attempt,
    interaction: &'a dyn Interaction,
    methods: MethodSet,
) -> BoxFuture<'a, Result<Step>> {
    Box::pin(authenticate_with_methods(
        handle,
        settings,
        remembered,
        attempt,
        interaction,
        methods,
        None,
    ))
}

async fn challenge(
    handle: &mut Handle<Client>,
    settings: &Settings,
    remembered: &mut Remembered,
    attempt: &mut Attempt,
    interaction: &dyn Interaction,
    mut methods: MethodSet,
) -> Result<Step> {
    const STEP_NAME: &str = text_later!("logging in");
    let mut retry = attempt.refused_passwords > 0;
    for _ in 0..PASSWORD_TRIES {
        if !methods.contains(&MethodKind::KeyboardInteractive) {
            break;
        }
        let mut answer = deadline(STEP, STEP_NAME, async {
            Ok(handle.authenticate_keyboard_interactive_start(&settings.user, None).await)
        })
        .await?;
        let mut used_password = None;
        let mut used_code = false;
        loop {
            match answer {
                Err(_) if used_password.is_some() => {
                    return password_dropped(handle, settings, remembered, attempt, &methods).await;
                }
                Err(_) => return Ok(Step::Dropped),
                Ok(KeyboardInteractiveAuthResponse::Success) => {
                    if used_password.is_some() {
                        remembered.password = used_password;
                    }
                    remembered.one_time_code = used_code;
                    return Ok(Step::Authenticated);
                }
                Ok(KeyboardInteractiveAuthResponse::Failure {
                    mut remaining_methods,
                    partial_success,
                }) => {
                    if partial_success && remaining_methods.contains(&MethodKind::PublicKey) {
                        attempt
                            .note(text!("interactive login"), AttemptOutcome::AcceptedMoreRequired);
                        remaining_methods.remove(MethodKind::KeyboardInteractive);
                        return after_password(
                            handle,
                            settings,
                            remembered,
                            attempt,
                            interaction,
                            remaining_methods,
                        )
                        .await;
                    }
                    if !partial_success && dropped(handle, &remaining_methods).await {
                        return match used_password {
                            Some(_) => {
                                password_dropped(handle, settings, remembered, attempt, &methods)
                                    .await
                            }
                            None => Ok(Step::Dropped),
                        };
                    }
                    methods = remaining_methods;
                    if used_password.is_some() && !partial_success {
                        remembered.password = None;
                    }
                    retry = !partial_success;
                    break;
                }
                Ok(KeyboardInteractiveAuthResponse::InfoRequest {
                    instructions, prompts, ..
                }) => {
                    let mut responses = Vec::new();
                    for prompt in prompts {
                        // Many servers ask for the plain account password this way.
                        let is_password =
                            !prompt.echo && asks_for_password(&prompt.prompt, &settings.user);
                        let secret = match &remembered.password {
                            Some(password) if is_password => password.clone(),
                            _ => {
                                let request = match is_password {
                                    true => SecretRequest::Password {
                                        user: settings.user.clone(),
                                        host: settings.hostname.clone(),
                                        port: settings.port,
                                        attempts: attempt.report.clone(),
                                        retry,
                                    },
                                    false => SecretRequest::Challenge {
                                        host: settings.hostname.clone(),
                                        instructions: instructions.clone(),
                                        prompt: prompt.prompt.clone(),
                                        echo: prompt.echo,
                                    },
                                };
                                interaction.secret(request).await.ok_or_else(cancelled)?
                            }
                        };
                        used_code |= !is_password;
                        if is_password {
                            remembered.password = Some(secret.clone());
                            used_password = Some(secret.clone());
                        }
                        responses.push(secret.to_string());
                    }
                    answer = deadline(STEP, STEP_NAME, async {
                        Ok(handle.authenticate_keyboard_interactive_respond(responses).await)
                    })
                    .await?;
                }
            }
        }
    }
    attempt.note(text!("interactive login"), AttemptOutcome::Refused);
    Err(attempt.failure(settings, &methods))
}

/// Whether a prompt is certain to mean the account password. Every word has to be a familiar one,
/// because the saved password is sent without asking, and "One-time password", "New password" or
/// "Password + code" want something else. Anything unfamiliar is shown to the user as it is.
fn asks_for_password(prompt: &str, user: &str) -> bool {
    const FAMILIAR: [&str; 14] = [
        "password", "enter", "please", "your", "the", "for", "user", "account", "login", "ssh",
        "unix", "ldap", "kerberos", "domain",
    ];
    let user = user.to_lowercase();
    let is_user = |word: &str| {
        let word = word.strip_suffix("'s").unwrap_or(word);
        word == user || word.strip_prefix(&user).is_some_and(|rest| rest.starts_with('@'))
    };
    let prompt = prompt.to_lowercase();
    let mut words = prompt
        .split_whitespace()
        .map(|word| word.trim_matches([':', '.', '(', ')', '\'', '`', '"', '\u{2019}']))
        .filter(|word| !word.is_empty());
    let mut has_password = false;
    words.all(|word| {
        has_password |= word == "password";
        FAMILIAR.contains(&word) || is_user(word)
    }) && has_password
}

#[cfg(test)]
mod tests {
    use std::{fs, net::Ipv4Addr};

    use async_trait::async_trait;
    use russh::server::{self, Auth, PublicKeyOffer, VerifiedPublicKey};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{
        TrustDecision, TrustQuestion,
        sftp::{KeyKind, SshTarget, config::resolve, connection::log_in, generate_key},
    };

    /// Wants two different ones of these keys, like OpenSSH with `AuthenticationMethods publickey,publickey`.
    #[derive(Clone)]
    struct Strict {
        keys: Vec<PublicKey>,
        used: Vec<PublicKey>,
    }

    impl Strict {
        fn check(&self, key: &PublicKey) -> Auth {
            let is_known = self.keys.iter().any(|known| known.key_data() == key.key_data());
            let is_used = self.used.iter().any(|used| used.key_data() == key.key_data());
            match is_known && !is_used {
                true => Auth::Accept,
                false => Self::refuse(false),
            }
        }

        fn refuse(partial_success: bool) -> Auth {
            let proceed_with_methods = Some((&[MethodKind::PublicKey][..]).into());
            Auth::Reject { proceed_with_methods, partial_success }
        }
    }

    /// Wants the password and then a key, like OpenSSH with `AuthenticationMethods password,publickey`.
    #[derive(Clone)]
    struct PasswordFirst {
        key: PublicKey,
        is_known: bool,
    }

    impl PasswordFirst {
        fn refuse(&self, partial_success: bool) -> Auth {
            let next = if self.is_known { MethodKind::PublicKey } else { MethodKind::Password };
            Auth::Reject { proceed_with_methods: Some((&[next][..]).into()), partial_success }
        }
    }

    impl server::Handler for PasswordFirst {
        type Error = russh::Error;

        async fn auth_none(&mut self, _: &str) -> Result<Auth, russh::Error> {
            Ok(self.refuse(false))
        }

        async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, russh::Error> {
            self.is_known = password == "correct horse";
            Ok(self.refuse(self.is_known))
        }

        async fn auth_publickey_offered(
            &mut self,
            _: &str,
            _: PublicKeyOffer<'_>,
        ) -> Result<Auth, russh::Error> {
            Ok(if self.is_known { Auth::Accept } else { self.refuse(false) })
        }

        async fn auth_publickey(
            &mut self,
            _: &str,
            key: VerifiedPublicKey<'_>,
        ) -> Result<Auth, russh::Error> {
            let is_right = self.is_known && key.public_key.key_data() == self.key.key_data();
            Ok(if is_right { Auth::Accept } else { self.refuse(false) })
        }
    }

    /// Trusts the server, and knows the password.
    struct Knowing;

    #[async_trait]
    impl Interaction for Knowing {
        async fn secret(&self, request: SecretRequest) -> Option<Secret> {
            matches!(request, SecretRequest::Password { retry: false, .. })
                .then(|| Secret::new("correct horse".into()))
        }

        async fn trust(&self, _: TrustQuestion) -> TrustDecision {
            TrustDecision::Once
        }
    }

    #[tokio::test]
    async fn a_key_can_be_required_after_the_password() {
        let dir = tempfile::tempdir().unwrap();
        let text = generate_key("mine", KeyKind::Ed25519).unwrap();
        fs::write(dir.path().join("mine"), text.as_str()).unwrap();
        let key = decode_secret_key(&text, None).unwrap().public_key().clone();
        let host = generate_key("host", KeyKind::Ed25519).unwrap();
        let config = Arc::new(server::Config {
            keys: vec![decode_secret_key(&host, None).unwrap()],
            // Nothing else counts before it, and the server says so.
            methods: (&[MethodKind::Password][..]).into(),
            auth_rejection_time: Duration::from_millis(1),
            ..Default::default()
        });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let server = PasswordFirst { key: key.clone(), is_known: false };
                let running = server::run_stream(config.clone(), stream, server).await.unwrap();
                tokio::spawn(running);
            }
        });
        let root = dir.path().to_str().unwrap().replace('\\', "/");
        let settings = async |strict: &str| {
            let file = dir.path().join("config");
            let config = format!(
                "Host test\nHostName 127.0.0.1\nPort {port}\nIdentityAgent none\n\
                 IdentityFile \"{root}/mine\"\nStrictHostKeyChecking {strict}\n\
                 UserKnownHostsFile \"{root}/known_hosts\"\nGlobalKnownHostsFile none\n"
            );
            fs::write(&file, config).unwrap();
            let target =
                SshTarget { host: "test".into(), config_file: Some(file), ..Default::default() };
            resolve(&target).await.unwrap()
        };
        let (mut remembered, mut trusted) = Default::default();
        log_in(&settings("ask").await, &mut remembered, &mut trusted, &Knowing, 0, None)
            .await
            .unwrap_or_else(|failure| panic!("{}", Error::from(failure)));

        // Whoever has it configured like this is not asked about new hosts.
        let (mut remembered, mut trusted) = Default::default();
        let settings = settings("yes").await;
        let failure = log_in(&settings, &mut remembered, &mut trusted, &Knowing, 0, None).await;
        assert_eq!(failure.err().map(Error::from).unwrap().kind, ErrorKind::Untrusted);
    }

    impl server::Handler for Strict {
        type Error = russh::Error;

        async fn auth_publickey_offered(
            &mut self,
            _: &str,
            offer: PublicKeyOffer<'_>,
        ) -> Result<Auth, russh::Error> {
            Ok(self.check(offer.public_key))
        }

        async fn auth_publickey(
            &mut self,
            _: &str,
            key: VerifiedPublicKey<'_>,
        ) -> Result<Auth, russh::Error> {
            let answer = self.check(key.public_key);
            if !matches!(answer, Auth::Accept) {
                return Ok(answer);
            }
            self.used.push(key.public_key.clone());
            Ok(if self.used.len() == 2 { Auth::Accept } else { Self::refuse(true) })
        }
    }

    /// Trusts the server, but answers no questions.
    struct Trusting;

    #[async_trait]
    impl Interaction for Trusting {
        async fn secret(&self, _: SecretRequest) -> Option<Secret> {
            None
        }

        async fn trust(&self, _: TrustQuestion) -> TrustDecision {
            TrustDecision::Once
        }
    }

    #[tokio::test]
    async fn every_key_that_the_server_requires_is_offered() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let text = generate_key(name, KeyKind::Ed25519).unwrap();
            fs::write(dir.path().join(name), text.as_str()).unwrap();
            decode_secret_key(&text, None).unwrap()
        };
        make("stranger");
        let keys = ["first", "second"].map(|name| make(name).public_key().clone()).to_vec();
        let config = Arc::new(server::Config {
            keys: vec![make("host")],
            auth_rejection_time: Duration::from_millis(1),
            ..Default::default()
        });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let server = Strict { keys: keys.clone(), used: vec![] };
                let running = server::run_stream(config.clone(), stream, server).await.unwrap();
                tokio::spawn(running);
            }
        });
        let settings = async |names: &[&str]| {
            let root = dir.path().to_str().unwrap().replace('\\', "/");
            let mut config = format!(
                "Host test\nHostName 127.0.0.1\nPort {port}\nIdentityAgent none\n\
                 UserKnownHostsFile \"{root}/known_hosts\"\nGlobalKnownHostsFile none\n"
            );
            for name in names {
                writeln!(config, "IdentityFile \"{root}/{name}\"").unwrap();
            }
            let file = dir.path().join("config");
            fs::write(&file, config).unwrap();
            let target =
                SshTarget { host: "test".into(), config_file: Some(file), ..Default::default() };
            resolve(&target).await.unwrap()
        };

        for names in [&["first", "second"][..], &["first", "stranger", "second"]] {
            let settings = settings(names).await;
            let (mut remembered, mut trusted) = Default::default();
            // The second time, it begins with the key that was the last one before.
            for _ in 0..2 {
                log_in(&settings, &mut remembered, &mut trusted, &Trusting, 0, None)
                    .await
                    .unwrap_or_else(|failure| panic!("{names:?}: {}", Error::from(failure)));
            }
        }

        // One is not enough, and counts only once.
        let settings = settings(&["first"]).await;
        let (mut remembered, mut trusted) = Default::default();
        let failure = log_in(&settings, &mut remembered, &mut trusted, &Trusting, 0, None).await;
        let error = failure.err().map(Error::from).unwrap();
        assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
        assert!(error.message.contains("first: accepted, but not sufficient"), "{error}");
        assert!(!error.message.contains("refused"), "{error}");
    }

    #[test]
    fn one_odd_key_does_not_hide_the_others_of_an_agent() {
        let key = PublicKey::from_openssh(include_str!("../../tests/keys/mldsa44_ed25519.pub"));
        let certificate = include_str!("../../tests/keys/mldsa44_ed25519-cert.pub");
        let blobs = [
            b"\0\0\0\x0dssh-from-2040\0\0\0\x01x".to_vec(),
            Certificate::from_openssh(certificate).unwrap().to_bytes().unwrap(),
            key.unwrap().to_bytes().unwrap(),
        ];
        let mut answer = vec![12, 0, 0, 0, blobs.len() as u8];
        for part in blobs.iter().flat_map(|blob| [blob.as_slice(), b"work"]) {
            answer.extend((part.len() as u32).to_be_bytes());
            answer.extend(part);
        }
        let found = parse_identities(&answer).unwrap();
        assert!(matches!(
            found.as_slice(),
            [AgentIdentity::Certificate { .. }, AgentIdentity::PublicKey { .. }]
        ));
        for identity in &found {
            assert_eq!(agent_key(identity).algorithm().as_str(), "ssh-mldsa44-ed25519");
            assert_eq!(agent_label(identity), "work (SSH agent)");
        }
        assert!(parse_identities(&answer[..answer.len() - 1]).is_err());
        assert!(parse_identities(&[5]).unwrap().is_empty());
    }

    #[test]
    fn only_the_account_password_is_answered_with_it() {
        for prompt in [
            "Password: ",
            "password",
            "Enter your password:",
            "LDAP Password: ",
            "(Ada@example.com) Password: ",
            "ada@example.com's password: ",
            "Password for ada:",
            "Password for user 'ada':",
            "Password for ada@EXAMPLE.COM: ",
        ] {
            assert!(asks_for_password(prompt, "Ada"), "{prompt}");
        }
        for prompt in [
            "One-time password (OATH) for `ada': ",
            "One time password:",
            "Application password:",
            "New password: ",
            "Retype new password: ",
            "Password + verification code:",
            "Password or OTP:",
            "otp-md5 98 wi01309 ext\nPassword: ",
            "Password for bob:",
            "Passwordless code:",
            "Verification code: ",
            "Enter your login: ",
            "",
        ] {
            assert!(!asks_for_password(prompt, "Ada"), "{prompt}");
        }
    }
}
