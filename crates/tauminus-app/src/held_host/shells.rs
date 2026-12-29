// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The terminals this app keeps on saved hosts. What it must know to find
//! them again is written on this computer before one starts: a host lists
//! its sessions only once it can be reached, and the tabs are there before.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauminus_domain::agent_helper::HELPER_VERSION;
use tauminus_domain::hold::{HeldId, Launch, Nonce, Profile, Secret, StartFailure};
use tauminus_domain::{
    Encoding, Endpoint, HostId, HostName, HostRef, IdentityId, OsFamily, SavedHost, SessionId,
    SessionKind, SessionMeta, SessionOptions, TerminalSize, UserName,
};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::{HostDial, HostHolders, HostWay, Reached, Stopped};
use crate::agents::AgentSessions;
use crate::held::{
    DialError, Dialled, HeldError, HeldSession, HistoryLimit, HolderDial, Looks, attach_later,
    attach_under, numbers, profile,
};
use crate::ports::{
    AdmissionFence, BoxFuture, ConnectError, HeldNote, KeptState, Orphan, QueueFence, ScreenModel,
    SshConnection, TerminalStream,
};
use crate::{SessionEnd, SessionError, SessionManager};

/// Between two tries to end a session whose host was away, at first and later.
const SOONEST: Duration = Duration::from_secs(2);
const LATEST: Duration = Duration::from_secs(60);
/// How often in a row a host has to say that it cannot end a program. A look
/// at its processes may have failed once.
const GIVE_UP: u32 = 3;
/// How long the removal of a host waits for its sessions to end.
const REMOVAL: Duration = Duration::from_secs(10);
/// How long the way to it may take before that.
const REACHING: Duration = Duration::from_secs(5);
/// How many it ends at once: each takes up to two of the ten channels that a
/// server allows one connection by default.
const AT_ONCE: usize = 3;
const AGAIN: Duration = Duration::from_millis(300);

/// What this computer knows of one session on a host. No secret is in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSession {
    pub id: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    pub user: String,
    pub address: String,
    pub port: u16,
    /// Where its holder listens, once that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
    /// The release of the helper that started it. This app may have a newer
    /// one that is not on the host yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper: Option<String>,
    #[serde(default)]
    pub note: HeldNote,
    /// The user ended it while the host was away.
    #[serde(default)]
    pub ending: bool,
}

impl HostSession {
    fn new(id: HeldId, host: &SavedHost, note: &HeldNote) -> Self {
        Self {
            id: id.to_string(),
            host: host.id.as_str().to_owned(),
            identity: host.identity.as_ref().map(|id| id.as_str().to_owned()),
            user: host.login.user.as_str().to_owned(),
            address: host.login.host.as_str().to_owned(),
            port: host.login.port,
            socket: None,
            helper: Some(HELPER_VERSION.to_owned()),
            note: note.clone(),
            ending: false,
        }
    }

    /// `None` when it is not something this version wrote.
    fn read(&self) -> Option<(HeldId, SavedHost)> {
        let login = Endpoint::new(
            UserName::parse(&self.user).ok()?,
            HostName::parse(&self.address).ok()?,
            self.port,
        );
        let identity = match &self.identity {
            Some(id) => Some(IdentityId::parse(id).ok()?),
            None => None,
        };
        let host = SavedHost {
            id: HostId::parse(&self.host).ok()?,
            identity,
            login: login.ok()?,
        };
        Some((self.id.parse().ok()?, host))
    }
}

/// Keeps [`HostSession`]s over a restart of the app. Its calls block.
pub trait HostSessionStore: Send + Sync + 'static {
    /// # Errors
    /// When nobody can tell which there are.
    fn load(&self) -> io::Result<Vec<HostSession>>;
    /// Writes one, in place of what was there under its id. It is on the disk
    /// when this returns.
    ///
    /// # Errors
    /// When it is not.
    fn save(&self, session: &HostSession) -> io::Result<()>;
    /// # Errors
    /// When it is still there.
    fn remove(&self, id: &str) -> io::Result<()>;

    /// The hosts the helper was seen on, as far as anybody can tell.
    fn helped(&self) -> Vec<String>;
    /// # Errors
    /// When they are not written down.
    fn set_helped(&self, hosts: &[String]) -> io::Result<()>;
}

/// Finds the saved hosts and the helper on them, without signing in.
pub trait HostLinks: Send + Sync + 'static {
    /// The open link of a saved host.
    fn link<'a>(
        &'a self,
        host: &'a HostId,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, String>>;

    /// The checked helper on the host: looked for over its open link, or over
    /// `own` when it has none.
    fn helper<'a>(
        &'a self,
        host: &'a HostId,
        own: Option<&'a Arc<dyn SshConnection>>,
    ) -> BoxFuture<'a, Result<String, NoHelper>>;

    /// The same for the release `version`, which an earlier version of this
    /// app installed and which stays there after an update.
    fn older_helper<'a>(
        &'a self,
        host: &'a HostId,
        own: Option<&'a Arc<dyn SshConnection>>,
        version: &'a str,
    ) -> BoxFuture<'a, Result<String, NoHelper>>;
}

/// Why no helper can be used on a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NoHelper {
    #[error("the host has no guard helper")]
    Absent,
    #[error("the host's guard helper is not the one this app runs")]
    Unusable,
    #[error("the host's guard helper could not be checked")]
    Unknown,
}

/// Gives a session's secret. It may ask the user's keychain, and blocks.
pub type SessionSecret = Arc<dyn Fn(HeldId) -> Result<Secret, String> + Send + Sync>;
/// Gives bytes nobody can guess, new at every call.
pub type NewNonce = Arc<dyn Fn() -> io::Result<Nonce> + Send + Sync>;

/// Why a terminal is not kept on its host.
#[derive(Debug, thiserror::Error)]
pub enum NotKept {
    /// No terminal can open there, kept or not.
    #[error(transparent)]
    Failed(ConnectError),
    /// Nothing runs. A terminal that ends with the app still can.
    #[error("{0}")]
    Plain(String),
}

/// Starts terminals in holders on saved hosts and finds them again.
#[derive(Clone)]
pub struct HostShells(Arc<Shared>);

struct Shared {
    links: Arc<dyn HostLinks>,
    store: Arc<dyn HostSessionStore>,
    secret: SessionSecret,
    nonce: NewNonce,
    history: HistoryLimit,
    client: [u8; 16],
    /// `None` until the page said its colours.
    profile: watch::Sender<Option<Profile>>,
    /// What this run knows of the sessions, as it is on the disk.
    known: Mutex<Vec<HostSession>>,
    /// Serializes record updates and removals, including their store calls.
    writing: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    /// The hosts the helper was seen on, once they were read.
    helped: tokio::sync::Mutex<Option<Vec<String>>>,
    /// The sessions that are being ended in the background.
    ending: Mutex<HashSet<HeldId>>,
    /// What became of the last terminal that each host was asked to keep:
    /// nothing, or why it could not.
    kept: Mutex<HashMap<HostId, Option<String>>>,
}

impl Shared {
    fn kept(&self) -> std::sync::MutexGuard<'_, HashMap<HostId, Option<String>>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl std::fmt::Debug for HostShells {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostShells").finish_non_exhaustive()
    }
}

/// An agent CLI to start on a host that is no Windows machine. It gets the
/// environment of the sign-in, and `env` on top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAgent {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    /// `None` for the home folder.
    pub folder: Option<String>,
}

impl HostAgent {
    fn launch(&self) -> Launch {
        let bytes = |text: &String| text.as_bytes().to_vec();
        let mut launch = blank();
        launch.argv = self.argv.iter().map(bytes).collect();
        launch.cwd = self.folder.as_ref().map(bytes).unwrap_or_default();
        let env = self.env.iter();
        launch
            .env
            .extend(env.map(|(name, value)| (bytes(name), bytes(value))));
        launch
    }
}

/// The launch of an account's shell, before it is anybody's session.
fn blank() -> Launch {
    Launch {
        session: HeldId::from_bytes([0; 16]),
        secret: Secret::from_bytes([0; 32]),
        argv: Vec::new(),
        arg0: None,
        cwd: Vec::new(),
        account: true,
        env: vec![(b"TERM".to_vec(), b"xterm-256color".to_vec())],
        size: TerminalSize::default(),
        folder: Vec::new(),
        profile: Profile::default(),
        full_access: false,
        history: Launch::HISTORY,
        note: Vec::new(),
    }
}

/// What starts `options`' shell on the host, or why only the app itself can
/// give it what it asks for.
fn launch_of(options: &SessionOptions) -> Result<Launch, &'static str> {
    if options.forward_agent {
        // A holder outlives the connection the agent's socket belongs to.
        return Err("the host uses the keys of this computer");
    }
    if options.encoding != Encoding::Utf8 {
        return Err("the host does not speak UTF-8");
    }
    let folder = options.folder.as_ref();
    if folder.is_some_and(|folder| folder.family() == OsFamily::Windows) {
        return Err("the host runs Windows");
    }
    let bytes = |text: &str| text.as_bytes().to_vec();
    let argv = options.shell.iter().flat_map(|(program, args)| {
        std::iter::once(program.as_str()).chain(args.iter().map(String::as_str))
    });
    let mut launch = blank();
    launch.argv = argv.map(bytes).collect();
    launch.cwd = folder.map_or_else(Vec::new, |folder| bytes(folder.as_str()));
    let env = options.env.iter();
    launch
        .env
        .extend(env.map(|one| (bytes(one.name()), bytes(one.value()))));
    Ok(launch)
}

fn held(id: SessionId) -> HeldId {
    HeldId::from_bytes(id.get().to_be_bytes())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| error.to_string())
}

impl HostShells {
    /// # Errors
    /// When the system gives no random bytes.
    pub fn new(
        links: Arc<dyn HostLinks>,
        store: Arc<dyn HostSessionStore>,
        secret: SessionSecret,
        nonce: NewNonce,
        history: HistoryLimit,
    ) -> io::Result<Self> {
        let mut client = [0; 16];
        client.copy_from_slice(&nonce()?[..16]);
        Ok(Self(Arc::new(Shared {
            links,
            store,
            secret,
            nonce,
            history,
            client,
            profile: watch::Sender::new(None),
            known: Mutex::default(),
            writing: Mutex::default(),
            helped: tokio::sync::Mutex::default(),
            ending: Mutex::default(),
            kept: Mutex::default(),
        })))
    }

    /// The colours of the terminals from now on, also of those that run.
    pub fn set_looks(&self, looks: &Looks) {
        let new = Some(profile(looks));
        self.0.profile.send_if_modified(|now| {
            let changed = *now != new;
            *now = new;
            changed
        });
    }

    /// Opens a shell on the host `connection` reaches that goes on without
    /// this app. `id` is the session's from now on.
    ///
    /// # Errors
    /// [`NotKept`].
    pub async fn open(
        &self,
        id: SessionId,
        host: &SavedHost,
        connection: Arc<dyn SshConnection>,
        options: &SessionOptions,
        size: TerminalSize,
        note: &HeldNote,
    ) -> Result<TerminalStream, NotKept> {
        let opened = match launch_of(options) {
            Ok(launch) => {
                self.start(id, host, connection, launch, size, note, None)
                    .await
            }
            Err(why) => Err(NotKept::Plain(why.into())),
        };
        self.remember(&host.id, opened)
    }

    fn remember<T>(&self, host: &HostId, opened: Result<T, NotKept>) -> Result<T, NotKept> {
        let said = match &opened {
            Ok(_) => None,
            Err(NotKept::Plain(why)) => Some(why.clone()),
            // No terminal opened at all.
            Err(NotKept::Failed(_)) => return opened,
        };
        self.0.kept().insert(host.clone(), said);
        opened
    }

    /// Whether terminals on `host` go on without the app, as far as the last
    /// one showed: `Err` says why not. `None` while there was none, in this run
    /// or kept from an earlier one.
    pub fn outlive(&self, host: &HostId) -> Option<Result<(), String>> {
        let Some(said) = self.0.kept().get(host).cloned() else {
            let kept = self.known().iter().any(|one| one.host == host.as_str());
            return kept.then_some(Ok(()));
        };
        Some(said.map_or(Ok(()), Err))
    }

    /// Whether the release this app starts terminals with is on `host`, for
    /// older ones there to become.
    ///
    /// # Errors
    /// Why it is not.
    pub async fn installed(&self, host: &HostId) -> Result<(), NoHelper> {
        self.0.links.helper(host, None).await.map(|_| ())
    }

    /// Opens an agent the same way, if the decision of `fence` holds when its
    /// program starts. It has no other terminal to fall back on once it may
    /// have started: a second one could do its work twice.
    ///
    /// # Errors
    /// [`NotKept`].
    #[expect(clippy::too_many_arguments, reason = "each says another thing")]
    pub async fn open_agent(
        &self,
        id: SessionId,
        host: &SavedHost,
        connection: Arc<dyn SshConnection>,
        agent: &HostAgent,
        size: TerminalSize,
        note: &HeldNote,
        fence: &AdmissionFence,
    ) -> Result<TerminalStream, NotKept> {
        let launch = agent.launch();
        let opened = self.start(id, host, connection, launch, size, note, Some(fence));
        self.remember(&host.id, opened.await)
    }

    #[expect(clippy::too_many_arguments, reason = "each says another thing")]
    async fn start(
        &self,
        id: SessionId,
        host: &SavedHost,
        connection: Arc<dyn SshConnection>,
        mut launch: Launch,
        size: TerminalSize,
        note: &HeldNote,
        fence: Option<&AdmissionFence>,
    ) -> Result<TerminalStream, NotKept> {
        let plain = NotKept::Plain;
        let failed = |why: String| NotKept::Failed(ConnectError::Protocol(why));
        let id = held(id);
        // Most hosts have no helper. Some devices close a connection that asks
        // for more than a shell, and a look takes a dozen round trips, so a
        // terminal's own connection is only used where one was seen before.
        let own = self.helped(&host.id).await.then_some(&connection);
        let seen = self.0.links.helper(&host.id, own).await;
        match seen {
            Ok(_) => self.set_helped(&host.id, true).await,
            Err(NoHelper::Absent) => self.set_helped(&host.id, false).await,
            Err(_) => {}
        }
        seen.map_err(|why| plain(why.to_string()))?;
        let way = self.way(&host.id, Some(connection), None);
        let session = self.session(id, Some(size)).await.map_err(plain)?;
        launch.session = id;
        launch.secret = session.secret.clone();
        launch.size = size;
        launch.full_access = note.full_access;
        launch.history = (self.0.history)(Some(&host.id));
        launch.note = serde_json::to_vec(note).map_err(|error| plain(error.to_string()))?;
        let looks = self.0.profile.borrow().clone();
        launch.profile = looks.unwrap_or_else(|| profile(&Looks::default()));
        let record = HostSession::new(id, host, note);
        let mut opening = Opening {
            shells: self,
            id,
            host: &host.id,
            over: false,
        };
        if let Err(why) = self.save(record).await {
            opening.over = true;
            self.forget(id).await;
            return Err(plain(why));
        }

        let holders = HostHolders::new(way);
        let waiting = match holders.start(&launch).await {
            Ok(waiting) => waiting,
            Err(why) => {
                // Its program runs only once somebody attaches.
                opening.over = true;
                self.forget(id).await;
                return Err(plain(why));
            }
        };
        if !self.note_socket(id, &waiting.socket).await {
            // Nobody attaches, so it ends with nothing run.
            opening.over = true;
            return Err(failed("the host was removed".into()));
        }
        let dial = self.dial(&holders, id, Some(waiting.socket));
        let fenced = fence.map(|fence| fence as &dyn QueueFence);
        let attached = attach_under(dial, session, fenced).await;
        opening.over = true;
        match attached {
            Ok(held) => Ok(held.stream),
            Err(HeldError::Start(failure)) => {
                self.forget(id).await;
                Err(match failure {
                    StartFailure::Folder => NotKept::Failed(ConnectError::FolderUnavailable(
                        "is missing or inaccessible",
                    )),
                    failure => plain(format!("the shell did not start: {failure:?}")),
                })
            }
            Err(HeldError::Withheld) => {
                // Nobody attaches, so it ends with nothing run.
                self.forget(id).await;
                Err(failed("host policy changed: agent not started".into()))
            }
            Err(error) => {
                // It may run. The user gets another shell in its place.
                self.end_later(id, &host.id).await;
                Err(match fence {
                    Some(_) => failed(format!("the agent was not started: {error}")),
                    None => plain(error.to_string()),
                })
            }
        }
    }

    /// Shows the sessions from before this run of the app again. Those whose
    /// host is away wait for it. The agents among them are in `agents` again.
    /// `false` when the records could not be read.
    pub async fn restore(
        &self,
        sessions: &SessionManager,
        agents: Option<(&Arc<AgentSessions>, &dyn ScreenModel)>,
    ) -> bool {
        let store = Arc::clone(&self.0.store);
        let found = match blocking(move || store.load()).await {
            Ok(Ok(found)) => found,
            Ok(Err(error)) => {
                warn!(%error, "the sessions kept on hosts are not known");
                return false;
            }
            Err(why) => {
                warn!(why, "the sessions kept on hosts are not known");
                return false;
            }
        };
        for record in found {
            let Some((id, host)) = record.read() else {
                warn!(id = record.id, "a session's record says nothing useful");
                continue;
            };
            // A later look finds those that this run opened too.
            if self.known().iter().any(|one| one.id == record.id) {
                continue;
            }
            if record.ending {
                self.known().push(record);
                self.end_later(id, &host.id).await;
                continue;
            }
            let shown = SessionId::new(u128::from_be_bytes(*id.as_bytes()));
            let slot = sessions.reserve_as(shown);
            if matches!(slot, Err(SessionError::Here(_))) {
                continue;
            }
            self.known().push(record.clone());
            let slot = match slot {
                Ok(slot) => slot,
                Err(error) => {
                    warn!(%id, %error, "a session on a host is not shown");
                    continue;
                }
            };
            let agent = record.note.agent.as_ref();
            let at = HostRef::Saved(host.id.clone());
            let meta = SessionMeta {
                kind: SessionKind::Ssh,
                // An agent names its host only, as when it was opened: nothing
                // from the vault is typed into it.
                host: agent.is_none().then(|| host.clone()),
                opened_from: agent.is_some().then(|| host.id.clone()),
                transfers: agent.is_none(),
                agent: agent.is_some(),
                software_flow: false,
            };
            let session = match self.session(id, None).await {
                Ok(session) => session,
                Err(why) => {
                    // The next start may read the key again.
                    warn!(%id, why, "a session on a host cannot be reached");
                    let words = "This session cannot be reached. It may still run on its host.";
                    let end = SessionEnd {
                        code: None,
                        lost: true,
                    };
                    sessions.keep_ended(slot, meta, words, end, None);
                    continue;
                }
            };
            let holders = HostHolders::new(self.way(&host.id, None, record.helper.clone()));
            let dial = self.dial(&holders, id, record.socket);
            let back = agent.zip(agents).and_then(|(agent, (list, screens))| {
                let back = list.returning(agent, &at);
                let back = back.inspect_err(|error| {
                    warn!(%id, %error, "a kept agent is not in the list");
                });
                Some((back.ok()?, list, screens))
            });
            let follower = back.as_ref().map(|(one, ..)| Arc::clone(&one.follower));
            sessions.attach_kept(slot, attach_later(dial, session), meta, follower);
            if let Some((one, list, screens)) = back {
                // Its screen says its size when the host answers.
                list.returned(&one, shown, screens, TerminalSize::default(), sessions);
            }
        }
        true
    }

    async fn helped(&self, host: &HostId) -> bool {
        let mut helped = self.0.helped.lock().await;
        if helped.is_none() {
            let store = Arc::clone(&self.0.store);
            *helped = blocking(move || store.helped()).await.ok();
        }
        helped.iter().flatten().any(|one| one == host.as_str())
    }

    async fn set_helped(&self, host: &HostId, has: bool) {
        if self.helped(host).await == has {
            return;
        }
        let mut helped = self.0.helped.lock().await;
        let hosts = helped.get_or_insert_default();
        hosts.retain(|one| one != host.as_str());
        if has {
            hosts.push(host.as_str().to_owned());
        }
        let (store, hosts) = (Arc::clone(&self.0.store), hosts.clone());
        if let Ok(Err(error)) = blocking(move || store.set_helped(&hosts)).await {
            debug!(%host, %error, "whether the host has the helper is not written down");
        }
    }

    async fn session(&self, id: HeldId, size: Option<TerminalSize>) -> Result<HeldSession, String> {
        let secret = Arc::clone(&self.0.secret);
        Ok(HeldSession {
            id,
            secret: blocking(move || secret(id)).await??,
            size,
            client: self.0.client,
            profile: Some(self.0.profile.subscribe()),
        })
    }

    /// `older` is the release that keeps what is to be reached.
    fn way(
        &self,
        host: &HostId,
        own: Option<Arc<dyn SshConnection>>,
        older: Option<String>,
    ) -> Arc<Way> {
        // It becomes a part of a path.
        let older = older.filter(|older| older != HELPER_VERSION && numbers(older).is_some());
        Arc::new(Way {
            older,
            host: host.clone(),
            own: Mutex::new(own),
            links: Arc::clone(&self.0.links),
            nonce: Arc::clone(&self.0.nonce),
        })
    }

    fn dial(&self, holders: &HostHolders, id: HeldId, socket: Option<String>) -> Arc<Kept> {
        Arc::new(Kept {
            dial: holders.dial(id, socket),
            shells: Arc::downgrade(&self.0),
        })
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Vec<HostSession>> {
        self.0.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn writing(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut writing = self
            .0
            .writing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(lock) = writing.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        writing.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        writing.insert(id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    async fn save(&self, record: HostSession) -> Result<(), String> {
        let writing = self.writing(&record.id).lock_owned().await;
        self.save_under_lock(record, writing).await
    }

    /// The caller holds `writing` through the in-memory and store changes.
    async fn save_under_lock(
        &self,
        record: HostSession,
        writing: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<(), String> {
        {
            let mut known = self.known();
            known.retain(|one| one.id != record.id);
            known.push(record.clone());
        }
        let store = Arc::clone(&self.0.store);
        let saved = blocking(move || {
            // Keep the lock until the disk write ends, even if the caller is cancelled.
            let _writing = writing;
            store.save(&record)
        })
        .await?;
        saved.map_err(|error| format!("the session could not be written down: {error}"))
    }

    async fn forget(&self, id: HeldId) {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        self.known().retain(|one| one.id != name);
        let store = Arc::clone(&self.0.store);
        if let Ok(Err(error)) = blocking(move || {
            let _writing = writing;
            store.remove(&name)
        })
        .await
        {
            warn!(%id, %error, "a session's record stays");
        }
    }

    /// Writes down where a session that was just started listens. `false` when
    /// it was forgotten meanwhile, as its host was removed: that stays so.
    async fn note_socket(&self, id: HeldId, socket: &str) -> bool {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        // Not the record it began with: the session may be about to end by now.
        let record = self.known().iter().find(|one| one.id == name).cloned();
        let Some(mut record) = record else {
            return false;
        };
        record.socket = Some(socket.to_owned());
        if let Err(why) = self.save_under_lock(record, writing).await {
            debug!(%id, why, "the socket of a session is asked for again later");
        }
        true
    }

    /// Writes down that the session is to end, so that a later run of the app
    /// sees to it if this one cannot. False when nothing is known of it.
    async fn mark_ending(&self, id: HeldId) -> bool {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        let record = self.known().iter().find(|one| one.id == name).cloned();
        let Some(mut record) = record else {
            return false;
        };
        if !record.ending {
            record.ending = true;
            if let Err(why) = self.save_under_lock(record, writing).await {
                warn!(%id, why, "a session is only ended while this app runs");
            }
        }
        true
    }

    /// The host cannot end it. The record stays, so the next start shows the
    /// session again, and its tab says what goes on.
    async fn give_up(&self, id: HeldId) {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        let record = self.known().iter().find(|one| one.id == name).cloned();
        if let Some(mut record) = record {
            record.ending = false;
            if let Err(why) = self.save_under_lock(record, writing).await {
                warn!(%id, why, "the next start tries to end the session again");
            }
        }
    }

    /// Ends a session as soon as its host can be reached, also in a later run
    /// of the app.
    async fn end_later(&self, id: HeldId, host: &HostId) {
        if !self.mark_ending(id).await {
            return;
        }
        let new = {
            let ending = self.0.ending.lock();
            ending.unwrap_or_else(PoisonError::into_inner).insert(id)
        };
        if new {
            let name = id.to_string();
            let record = self.known().iter().find(|one| one.id == name).cloned();
            let (older, socket) = record.map_or((None, None), |one| (one.helper, one.socket));
            let holders = HostHolders::new(self.way(host, None, older));
            tokio::spawn(end(Arc::downgrade(&self.0), holders, id, socket));
        }
    }
}

impl HostShells {
    /// The user removes `host` from the app, which finds no way there any
    /// more once it did. Takes hold of the way to what it keeps there, and
    /// ends nothing yet: the removal may fail.
    pub async fn removing(&self, host: &HostId) -> Removing {
        let until = tokio::time::Instant::now() + REACHING;
        // One look for each release that keeps some of them.
        let releases: HashSet<_> = self.on(host).into_iter().map(|one| one.helper).collect();
        let mut looks = tokio::task::JoinSet::new();
        for release in releases {
            let way = self.way(host, None, release.clone());
            let nonce = Arc::clone(&self.0.nonce);
            looks.spawn(async move {
                let reach = async {
                    loop {
                        match way.helper().await {
                            Ok(reached) => return reached,
                            Err(why) => debug!(why, "a host that is removed is not reached yet"),
                        }
                        tokio::time::sleep(AGAIN).await;
                    }
                };
                let reached = tokio::time::timeout_at(until, reach).await.ok();
                let holders = reached.map(|Reached { connection, helper }| {
                    HostHolders::new(Arc::new(Open {
                        connection,
                        helper,
                        nonce,
                    }))
                });
                (release, holders)
            });
        }
        Removing {
            shells: self.clone(),
            host: host.clone(),
            ways: looks.join_all().await.into_iter().collect(),
        }
    }

    fn on(&self, host: &HostId) -> Vec<HostSession> {
        let of_host = |one: &&HostSession| one.host == host.as_str();
        self.known().iter().filter(of_host).cloned().collect()
    }
}

/// What the app keeps on a host that the user removes from it.
#[derive(Debug)]
#[must_use = "nothing ends before the host is gone from the app"]
pub struct Removing {
    shells: HostShells,
    host: HostId,
    ways: HashMap<Option<String>, Option<HostHolders>>,
}

impl Removing {
    /// The host is gone from the app. Ends what it keeps there, as far as
    /// the host answers soon, and forgets it. Returns how many may still run.
    pub async fn end(self) -> usize {
        let Self { shells, host, ways } = self;
        // Also those that were opened until the host was gone.
        let there = shells.on(&host);
        let mut ends = tokio::task::JoinSet::new();
        let turns = Arc::new(tokio::sync::Semaphore::new(AT_ONCE));
        let until = tokio::time::Instant::now() + REMOVAL;
        for record in there {
            let Ok(id) = record.id.parse::<HeldId>() else {
                continue;
            };
            let holders = ways.get(&record.helper).cloned().flatten();
            let (shells, turns) = (shells.clone(), Arc::clone(&turns));
            ends.spawn(async move {
                let ending = async {
                    let Some(holders) = holders else {
                        return false;
                    };
                    // Also after refusals: a later look at the processes may
                    // tell more, and nothing here can say so once this is over.
                    loop {
                        // Given back before the wait, so that one that cannot
                        // end yet does not hold up the others.
                        let turn = turns.acquire().await;
                        let Err(why) = holders.end(id, record.socket.as_deref()).await else {
                            return true;
                        };
                        drop(turn);
                        debug!(%id, %why, "a session on a removed host is not ended yet");
                        tokio::time::sleep(AGAIN).await;
                    }
                };
                let ended = tokio::time::timeout_at(until, ending).await;
                let ended = ended.unwrap_or(false);
                if !ended {
                    warn!(%id, "a session may still run on a removed host");
                }
                shells.forget(id).await;
                ended
            });
        }
        let ended = ends.join_all().await;
        ended.into_iter().filter(|ended| !ended).count()
    }
}

/// A connection that was open when the app forgot its host.
struct Open {
    connection: Arc<dyn SshConnection>,
    helper: String,
    nonce: NewNonce,
}

impl HostWay for Open {
    fn link(&self) -> BoxFuture<'_, Result<Arc<dyn SshConnection>, String>> {
        let open = self.connection.is_open();
        let link = open.then(|| Arc::clone(&self.connection));
        Box::pin(std::future::ready(
            link.ok_or_else(|| "the connection closed".into()),
        ))
    }

    fn helper(&self) -> BoxFuture<'_, Result<Reached, String>> {
        Box::pin(async move {
            Ok(Reached {
                connection: self.link().await?,
                helper: self.helper.clone(),
            })
        })
    }

    fn nonce(&self) -> io::Result<Nonce> {
        (self.nonce)()
    }
}

/// A session that is being opened. The user may stop that at any time, and
/// its program may run by then.
struct Opening<'a> {
    shells: &'a HostShells,
    id: HeldId,
    host: &'a HostId,
    over: bool,
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        if !self.over {
            let (shells, id, host) = (self.shells.clone(), self.id, self.host.clone());
            tokio::spawn(async move { shells.end_later(id, &host).await });
        }
    }
}

/// Why a session on a host is not ended yet.
#[derive(Debug, thiserror::Error)]
enum NotEnded {
    /// Its program is another user's, or nobody can tell which process it or
    /// its holder is.
    #[error("the host cannot end its program")]
    Refused,
    #[error("{0}")]
    Other(String),
}

impl NotEnded {
    /// How often in a row the host has refused by now.
    fn refused(&self, before: u32) -> u32 {
        match self {
            Self::Refused => before + 1,
            Self::Other(_) => 0,
        }
    }
}

impl From<String> for NotEnded {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

/// Tries until the session is over on its host, or the host has said a few
/// times that it cannot end it.
async fn end(shells: Weak<Shared>, holders: HostHolders, id: HeldId, socket: Option<String>) {
    let (mut wait, mut refused) = (SOONEST, 0);
    let name = id.to_string();
    loop {
        match holders.end(id, socket.as_deref()).await {
            Ok(()) => {
                info!(%id, "ended a session on a host that was away");
                if let Some(shells) = shells.upgrade() {
                    HostShells(shells).forget(id).await;
                }
                return;
            }
            Err(why) => {
                debug!(%id, %why, "a session on a host is not ended yet");
                refused = why.refused(refused);
            }
        }
        if refused == GIVE_UP {
            warn!(%id, "a session on a host cannot be ended, the next start of the app says so");
            if let Some(shells) = shells.upgrade() {
                HostShells(shells).give_up(id).await;
            }
            return;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LATEST);
        let known = shells.upgrade().map(HostShells);
        if !known.is_some_and(|shells| shells.known().iter().any(|one| one.id == name)) {
            return;
        }
    }
}

impl HostHolders {
    /// Ends the session and clears what is left of it. Fine when there is
    /// none, if the host could know: it listened at `socket`.
    async fn end(&self, id: HeldId, socket: Option<&str>) -> Result<(), NotEnded> {
        let list = self.listed().await?;
        let (more, sure) = (list.more, list.lost_is_over);
        let first = list.look_up(id, socket)?;
        if first.as_ref().is_some_and(|one| one.waiting) {
            // What starts its program may still be on its way. If nothing
            // comes it ends by itself.
            return Err("nothing runs in it yet".to_owned().into());
        }
        match first.map(|one| one.session.state) {
            None if !more => return Ok(()),
            Some(KeptState::Ended { .. } | KeptState::Lost { .. }) => {}
            _ => {
                match self.stop(id).await? {
                    Stopped::Over => {}
                    Stopped::Ending => return Err("it takes its time to end".to_owned().into()),
                    Stopped::Refused => return Err(NotEnded::Refused),
                }
                // The first helpers do not say when they could not read what
                // the holder ran, and forget that when they are asked to.
                let unsure = Some(Orphan { pid: None });
                if !sure && self.listed().await?.orphan(id, socket)? == unsure {
                    return Err(NotEnded::Refused);
                }
            }
        }
        self.forget(id, false).await;
        let left = self.listed().await?.look_up(id, socket)?;
        match left.map(|one| one.session.state) {
            Some(KeptState::Here | KeptState::Unreachable | KeptState::Orphaned { .. }) => {
                Err("it still runs".to_owned().into())
            }
            _ => Ok(()),
        }
    }
}

/// The connection a terminal was opened on while that lasts, then the link
/// the app keeps to the host.
struct Way {
    host: HostId,
    older: Option<String>,
    own: Mutex<Option<Arc<dyn SshConnection>>>,
    links: Arc<dyn HostLinks>,
    nonce: NewNonce,
}

impl HostWay for Way {
    fn link(&self) -> BoxFuture<'_, Result<Arc<dyn SshConnection>, String>> {
        Box::pin(async move {
            let own = {
                let mut own = self.own.lock().unwrap_or_else(PoisonError::into_inner);
                if own.as_ref().is_some_and(|own| !own.is_open()) {
                    *own = None;
                }
                own.clone()
            };
            match own {
                Some(own) => Ok(own),
                None => self.links.link(&self.host).await,
            }
        })
    }

    fn helper(&self) -> BoxFuture<'_, Result<Reached, String>> {
        Box::pin(async move {
            let connection = self.link().await?;
            // Only a host whose helper was seen has a session to reach.
            let mut helper = self.links.helper(&self.host, Some(&connection)).await;
            if let (Err(why), Some(older)) = (&helper, &self.older) {
                debug!(%why, older, "a session is reached with the helper that started it");
                let links = &self.links;
                helper = links
                    .older_helper(&self.host, Some(&connection), older)
                    .await;
            }
            let helper = helper.map_err(|why| why.to_string())?;
            Ok(Reached { connection, helper })
        })
    }

    fn nonce(&self) -> io::Result<Nonce> {
        (self.nonce)()
    }
}

/// A [`HostDial`] that keeps this computer's record true.
struct Kept {
    dial: Arc<HostDial>,
    shells: Weak<Shared>,
}

impl Kept {
    fn shells(&self) -> Option<HostShells> {
        self.shells.upgrade().map(HostShells)
    }
}

impl HolderDial for Kept {
    fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
        self.dial.dial()
    }

    fn patience(&self) -> Duration {
        self.dial.patience()
    }

    fn shared(&self) -> bool {
        self.dial.shared()
    }

    fn nonce(&self) -> Result<Nonce, DialError> {
        self.dial.nonce()
    }

    fn clear(&self, told: bool) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.dial.clear(told).await;
            self.over().await;
        })
    }

    fn orphan(&self) -> BoxFuture<'_, Result<Option<Orphan>, String>> {
        self.dial.orphan()
    }

    fn explained(&self) -> bool {
        self.dial.explained()
    }

    fn over(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(shells) = self.shells() {
                shells.forget(self.dial.id()).await;
            }
        })
    }

    fn ending(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(shells) = self.shells() {
                shells.mark_ending(self.dial.id()).await;
            }
        })
    }

    fn end_later(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let Some(shells) = self.shells() else {
                return false;
            };
            let id = self.dial.id();
            let name = id.to_string();
            let host = {
                let known = shells.known();
                let one = known.iter().find(|one| one.id == name);
                one.and_then(|one| HostId::parse(&one.host).ok())
            };
            // Its host was removed from the app, which cannot do more.
            let Some(host) = host else { return true };
            shells.end_later(id, &host).await;
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    struct NoLinks;

    impl HostLinks for NoLinks {
        fn link<'a>(
            &'a self,
            _: &'a HostId,
        ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, String>> {
            unreachable!()
        }

        fn helper<'a>(
            &'a self,
            _: &'a HostId,
            _: Option<&'a Arc<dyn SshConnection>>,
        ) -> BoxFuture<'a, Result<String, NoHelper>> {
            unreachable!()
        }

        fn older_helper<'a>(
            &'a self,
            _: &'a HostId,
            _: Option<&'a Arc<dyn SshConnection>>,
            _: &'a str,
        ) -> BoxFuture<'a, Result<String, NoHelper>> {
            unreachable!()
        }
    }

    #[derive(Default)]
    struct PausedStore {
        records: Mutex<Vec<HostSession>>,
        saving: tokio::sync::Notify,
        proceed: (Mutex<bool>, std::sync::Condvar),
    }

    impl HostSessionStore for PausedStore {
        fn load(&self) -> io::Result<Vec<HostSession>> {
            Ok(self.records.lock().unwrap().clone())
        }

        fn save(&self, record: &HostSession) -> io::Result<()> {
            self.saving.notify_one();
            let (ready, wake) = &self.proceed;
            let mut ready = ready.lock().unwrap();
            while !*ready {
                ready = wake.wait(ready).unwrap();
            }
            let mut records = self.records.lock().unwrap();
            records.retain(|one| one.id != record.id);
            records.push(record.clone());
            Ok(())
        }

        fn remove(&self, id: &str) -> io::Result<()> {
            self.records.lock().unwrap().retain(|one| one.id != id);
            Ok(())
        }

        fn helped(&self) -> Vec<String> {
            Vec::new()
        }

        fn set_helped(&self, _: &[String]) -> io::Result<()> {
            Ok(())
        }
    }

    impl PausedStore {
        /// Whether a save goes on until the end from now on.
        fn go(&self, on: bool) {
            *self.proceed.0.lock().unwrap() = on;
            self.proceed.1.notify_all();
        }

        fn ending(&self) -> Option<bool> {
            self.load().unwrap().first().map(|one| one.ending)
        }
    }

    fn shells(links: Arc<dyn HostLinks>, store: &Arc<PausedStore>) -> HostShells {
        HostShells::new(
            links,
            store.clone(),
            Arc::new(|_| Ok(Secret::from_bytes([0; 32]))),
            Arc::new(|| Ok([0; 32])),
            Arc::new(|_| Launch::HISTORY),
        )
        .unwrap()
    }

    fn saved_host() -> SavedHost {
        SavedHost {
            id: HostId::parse("test").unwrap(),
            identity: None,
            login: Endpoint::new(
                UserName::parse("test").unwrap(),
                HostName::parse("localhost").unwrap(),
                22,
            )
            .unwrap(),
        }
    }

    /// What `hold-stop` does on a [`FakeHost`].
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Stop {
        /// It fails and gives no reason, as the first helpers do.
        Refused,
        Ending,
        CutOff,
        Ends,
    }

    /// A host with one session, as its helper tells of it.
    #[derive(Clone)]
    struct FakeHost(Arc<FakeState>);

    struct FakeState {
        missing_after: std::sync::atomic::AtomicUsize,
        lists: std::sync::atomic::AtomicUsize,
        forgets: std::sync::atomic::AtomicUsize,
        /// Only an older release of the helper is there.
        older: std::sync::atomic::AtomicBool,
        /// The program that the list names, `None` when it names none.
        pid: Mutex<Option<u32>>,
        /// What the list says of the session, `None` when it has none.
        state: Mutex<Option<&'static str>>,
        stops: Mutex<std::collections::VecDeque<Stop>>,
        /// A session was asked for, and may be there now.
        launching: tokio::sync::Notify,
        launched: tokio::sync::Notify,
    }

    impl FakeHost {
        fn new(state: Option<&'static str>, stops: &[Stop]) -> Self {
            Self(Arc::new(FakeState {
                missing_after: std::sync::atomic::AtomicUsize::new(usize::MAX),
                lists: std::sync::atomic::AtomicUsize::new(0),
                forgets: std::sync::atomic::AtomicUsize::new(0),
                older: std::sync::atomic::AtomicBool::new(false),
                pid: Mutex::new(Some(4711)),
                state: Mutex::new(state),
                stops: Mutex::new(stops.iter().copied().collect()),
                launching: tokio::sync::Notify::new(),
                launched: tokio::sync::Notify::new(),
            }))
        }

        fn stops_left(&self) -> usize {
            self.0.stops.lock().unwrap().len()
        }

        fn says(&self, command: &str) -> String {
            const FAILED: &str = "tauminus-it-failed\n";
            const WHOLE: &str = "tauminus-list-is-whole\n";
            let older = self.0.older.load(Ordering::SeqCst);
            let mut state = self.0.state.lock().unwrap();
            if command.contains("hold-connect") {
                // Its holder does not answer.
                return String::new();
            }
            if command.contains("hold-list") {
                let look = self.0.lists.fetch_add(1, Ordering::SeqCst);
                if look >= self.0.missing_after.load(Ordering::SeqCst) {
                    let place = if older {
                        r#"{"folder":"/h","missing":true}"#
                    } else {
                        r#"{"folder":"/h","missing":true,"lost_is_over":true}"#
                    };
                    return format!("{place}\n{WHOLE}");
                }
                let id = HeldId::from_bytes([1; 16]);
                let row = state.map_or_else(String::new, |state| {
                    // The first helpers call a session lost also when nobody could tell.
                    let state = if older && state == "orphaned" {
                        "lost"
                    } else {
                        state
                    };
                    let record = self
                        .0
                        .pid
                        .lock()
                        .unwrap()
                        .map_or_else(|| "null".to_owned(), |pid| format!(r#"{{"pid":{pid}}}"#));
                    format!(r#"{{"id":"{id}","state":"{state}","record":{record}}}"#) + "\n"
                });
                let place = if older {
                    r#"{"folder":"/h","missing":false}"#
                } else {
                    r#"{"folder":"/h","missing":false,"lost_is_over":true}"#
                };
                return format!("{place}\n{row}{WHOLE}");
            }
            if command.contains("hold-forget") {
                self.0.forgets.fetch_add(1, Ordering::SeqCst);
                return WHOLE.into();
            }
            assert!(command.contains("hold-stop"), "{command}");
            let stop = self.0.stops.lock().unwrap().pop_front();
            match stop.expect("no more stops") {
                Stop::Refused => FAILED.into(),
                Stop::Ending => format!("tauminus-still-ending\n{FAILED}"),
                Stop::CutOff => String::new(),
                Stop::Ends => {
                    *state = None;
                    WHOLE.into()
                }
            }
        }
    }

    impl SshConnection for FakeHost {
        fn open_pipe<'a>(
            &'a self,
            command: &'a str,
        ) -> BoxFuture<'a, Result<Box<dyn crate::held::Duplex>, ConnectError>> {
            use tokio::io::AsyncWriteExt as _;
            let (near, mut far) = tokio::io::duplex(64 * 1024);
            if command.ends_with(" hold") {
                let host = self.clone();
                tokio::spawn(async move {
                    host.0.launching.notify_one();
                    host.0.launched.notified().await;
                    let ready = tauminus_domain::hold::Launched::Ready {
                        pid: 7,
                        socket: b"/h/one.sock".to_vec(),
                    };
                    let _ = far.write_all(&ready.encode()).await;
                });
            } else {
                let said = self.says(command);
                tokio::spawn(async move { far.write_all(said.as_bytes()).await });
            }
            Box::pin(async { Ok(Box::new(near) as Box<dyn crate::held::Duplex>) })
        }

        fn open_shell<'a>(
            &'a self,
            _: TerminalSize,
            _: &'a SessionOptions,
        ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
            unreachable!()
        }

        fn start_forward<'a>(
            &'a self,
            _: &'a tauminus_domain::Forward,
        ) -> BoxFuture<'a, Result<crate::ports::ForwardHandle, crate::ports::TunnelError>> {
            unreachable!()
        }

        fn open_sftp(
            &self,
        ) -> BoxFuture<'_, Result<Arc<dyn crate::ports::SftpPort>, ConnectError>> {
            unreachable!()
        }

        fn is_open(&self) -> bool {
            true
        }

        fn closed(&self) -> BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
    }

    impl HostLinks for FakeHost {
        fn link<'a>(
            &'a self,
            _: &'a HostId,
        ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, String>> {
            Box::pin(async { Ok(Arc::new(self.clone()) as Arc<dyn SshConnection>) })
        }

        fn helper<'a>(
            &'a self,
            _: &'a HostId,
            _: Option<&'a Arc<dyn SshConnection>>,
        ) -> BoxFuture<'a, Result<String, NoHelper>> {
            let found = if self.0.older.load(Ordering::SeqCst) {
                Err(NoHelper::Absent)
            } else {
                Ok("/h/guard".into())
            };
            Box::pin(async move { found })
        }

        fn older_helper<'a>(
            &'a self,
            _: &'a HostId,
            _: Option<&'a Arc<dyn SshConnection>>,
            version: &'a str,
        ) -> BoxFuture<'a, Result<String, NoHelper>> {
            let found = if self.0.older.load(Ordering::SeqCst) && version != HELPER_VERSION {
                Ok("/h/older".into())
            } else {
                Err(NoHelper::Absent)
            };
            Box::pin(async move { found })
        }
    }

    /// What a first view of a session showed.
    #[derive(Default)]
    struct Views {
        words: Mutex<Vec<u8>>,
        screens: Mutex<Vec<crate::ScreenSnapshot>>,
    }

    impl crate::ports::OutputSink for Arc<Views> {
        fn send_output(&self, _: u64, bytes: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
            self.words.lock().unwrap().extend(bytes);
            Ok(())
        }

        fn send_exit(&self, _: Option<u32>) {}

        fn send_screen(&self, _: u64, snapshot: crate::ScreenSnapshot) -> bool {
            self.screens.lock().unwrap().push(snapshot);
            true
        }
    }

    /// Whatever the list said before: a holder that answers nobody may be one
    /// that the host cannot tell from another process.
    #[tokio::test(start_paused = true)]
    async fn refusals_count_and_a_stop_on_its_way_does_not() {
        use Stop::{CutOff, Ending, Ends, Refused};
        // What the next start of the app finds: `false` shows the session.
        for (stops, left) in [
            (&[Refused; 3][..], Some(false)),
            (&[Ending, Ending, Ending, Ending, Ends], None),
            (&[CutOff, CutOff, CutOff, CutOff, Ends], None),
            (&[Refused, Refused, CutOff, Refused, Refused, Ends], None),
            (&[Ending, Refused, Refused, Refused], Some(false)),
        ] {
            for state in ["unreachable", "running", "orphaned"] {
                let what = format!("{state}, {stops:?}");
                let host = FakeHost::new(Some(state), stops);
                let store = Arc::new(PausedStore::default());
                store.go(true);
                let shells = shells(Arc::new(host.clone()), &store);
                let (id, saved) = (HeldId::from_bytes([1; 16]), saved_host());
                let record = HostSession::new(id, &saved, &HeldNote::default());
                shells.save(record).await.unwrap();
                shells.end_later(id, &saved.id).await;
                assert_eq!(store.ending(), Some(true), "{what}");
                let over = async {
                    while store.ending() == Some(true) {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                };
                let over = tokio::time::timeout(Duration::from_secs(300), over).await;
                assert!(over.is_ok(), "{what}: it is tried for ever");
                assert_eq!((store.ending(), host.stops_left()), (left, 0), "{what}");
            }
        }
    }

    /// Three refusals leave the session for the next start of the app.
    #[tokio::test(start_paused = true)]
    async fn a_session_that_refused_its_end_comes_back_with_its_warning_at_the_restart() {
        use Stop::Refused;
        for (state, older) in [("unreachable", false), ("orphaned", true)] {
            let what = format!("{state}, older {older}");
            let host = FakeHost::new(Some(state), &[Refused, Refused, Refused]);
            host.0.older.store(older, Ordering::SeqCst);
            *host.0.pid.lock().unwrap() = (!older).then_some(4711);
            let store = Arc::new(PausedStore::default());
            store.go(true);
            let shells = shells(Arc::new(host.clone()), &store);
            let saved = saved_host();
            let id = HeldId::from_bytes([1; 16]);
            let mut record = HostSession::new(id, &saved, &HeldNote::default());
            if older {
                record.helper = Some("0.0.6".to_owned());
            }
            shells.save(record).await.unwrap();
            shells.end_later(id, &saved.id).await;
            let over = async {
                while store.ending() == Some(true) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            let over = tokio::time::timeout(Duration::from_secs(300), over).await;
            assert!(over.is_ok(), "{what}: it is tried for ever");
            assert_eq!(store.ending(), Some(false), "{what}");
            assert_eq!(host.stops_left(), 0, "{what}");
            drop(shells);

            let restored = self::shells(Arc::new(host.clone()), &store);
            let sessions = SessionManager::new(crate::SessionConfig::default());
            assert!(restored.restore(&sessions, None).await, "{what}");
            let shown = SessionId::new(u128::from_be_bytes(*id.as_bytes()));
            assert!(
                sessions.list().iter().any(|one| one.id == shown),
                "{what}: the session comes back"
            );
            let kept = || {
                store
                    .load()
                    .unwrap()
                    .iter()
                    .any(|one| one.id == id.to_string())
            };
            assert!(kept(), "{what}: the record is not lost");

            if older {
                let views = Arc::new(Views::default());
                sessions.attach_view(shown, views.clone()).await.unwrap();
                let warned = async {
                    loop {
                        let words = || {
                            views
                                .screens
                                .lock()
                                .unwrap()
                                .iter()
                                .any(|screen| screen.contents.contains("may still run"))
                                || String::from_utf8_lossy(&views.words.lock().unwrap())
                                    .contains("may still run")
                        };
                        let lost = sessions
                            .list()
                            .into_iter()
                            .find(|one| one.id == shown)
                            .is_some_and(|one| one.end.is_some_and(|end| end.lost));
                        if words() && lost {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                };
                let warned = tokio::time::timeout(Duration::from_secs(5), warned).await;
                assert!(
                    warned.is_ok(),
                    "{what}: it says that its program may still run"
                );
                assert!(kept(), "{what}: the record stays until its tab is closed");
            } else {
                let away = async {
                    loop {
                        if sessions.away(shown).unwrap_or(false) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                };
                let away = tokio::time::timeout(Duration::from_secs(5), away).await;
                assert!(away.is_ok(), "{what}: it is out of reach again");
                assert!(
                    sessions
                        .list()
                        .into_iter()
                        .find(|one| one.id == shown)
                        .is_some_and(|one| one.end.is_none()),
                    "{what}: the session is not lost"
                );
            }
        }
    }

    /// A missing folder says nothing about the session's pending close.
    #[tokio::test(start_paused = true)]
    async fn a_missing_host_folder_keeps_the_close_until_its_session_returns() {
        for socket in [None, Some("/h/one.sock".to_owned())] {
            for (present, missing_after) in [(false, 0), (true, 0), (true, 1)] {
                let host = FakeHost::new(
                    present.then_some("running"),
                    if present { &[Stop::Ends] } else { &[] },
                );
                host.0.missing_after.store(missing_after, Ordering::SeqCst);
                let store = Arc::new(PausedStore::default());
                store.go(true);
                let shells = shells(Arc::new(host.clone()), &store);
                let saved = saved_host();
                let id = HeldId::from_bytes([1; 16]);
                let mut record = HostSession::new(id, &saved, &HeldNote::default());
                record.socket.clone_from(&socket);
                shells.save(record).await.unwrap();
                shells.end_later(id, &saved.id).await;
                tokio::time::sleep(Duration::from_secs(30)).await;
                assert_eq!(
                    store.ending(),
                    Some(true),
                    "missing folder, socket {socket:?}"
                );
                assert_eq!(
                    host.stops_left(),
                    usize::from(present && missing_after == 0)
                );
                // A new app reads the still-pending close and retries it.
                drop(shells);
                host.0.missing_after.store(usize::MAX, Ordering::SeqCst);
                let restored = self::shells(Arc::new(host.clone()), &store);
                let sessions = SessionManager::new(crate::SessionConfig::default());
                assert!(restored.restore(&sessions, None).await);
                tokio::time::timeout(Duration::from_secs(30), async {
                    while store.ending().is_some() {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(host.stops_left(), 0);
                assert_eq!(*host.0.state.lock().unwrap(), None);
            }
        }
    }

    /// Nothing of the app can tell of it later, so it goes on while it may.
    #[tokio::test(start_paused = true)]
    async fn a_removed_host_is_asked_again_after_refusals() {
        use Stop::{Ends, Refused};
        let host = FakeHost::new(Some("orphaned"), &[Refused, Refused, Refused, Ends]);
        let store = Arc::new(PausedStore::default());
        store.go(true);
        let shells = shells(Arc::new(host.clone()), &store);
        let saved = saved_host();
        let id = HeldId::from_bytes([1; 16]);
        let record = HostSession::new(id, &saved, &HeldNote::default());
        shells.save(record).await.unwrap();
        assert_eq!(shells.removing(&saved.id).await.end().await, 0);
        assert_eq!((host.stops_left(), store.ending()), (0, None));
        assert_eq!(*host.0.state.lock().unwrap(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_removed_host_reports_a_session_still_refused_at_the_deadline() {
        let host = FakeHost::new(Some("orphaned"), &[Stop::Refused; 100]);
        let store = Arc::new(PausedStore::default());
        store.go(true);
        let shells = shells(Arc::new(host.clone()), &store);
        let saved = saved_host();
        let id = HeldId::from_bytes([1; 16]);
        shells
            .save(HostSession::new(id, &saved, &HeldNote::default()))
            .await
            .unwrap();
        let removing = shells.removing(&saved.id).await;
        let began = tokio::time::Instant::now();
        assert_eq!(
            removing.end().await,
            1,
            "one remote session remains unresolved"
        );
        assert_eq!(began.elapsed(), Duration::from_secs(10));
        assert!(
            host.stops_left() < 97,
            "removal must continue past three refusals"
        );
        assert!(host.stops_left() > 0, "the deadline must stop retries");
        assert_eq!(*host.0.state.lock().unwrap(), Some("orphaned"));
        assert_eq!(
            store.ending(),
            None,
            "the removed host has no local reference"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_folder_lost_during_the_one_second_recheck_keeps_the_known_program() {
        for socket in [None, Some("/h/one.sock".to_owned())] {
            let host = FakeHost::new(Some("orphaned"), &[]);
            host.0.missing_after.store(2, Ordering::SeqCst);
            let holders = HostHolders::new(Arc::new(Open {
                connection: Arc::new(host.clone()),
                helper: "/h/guard".into(),
                nonce: Arc::new(|| Ok([0; 32])),
            }));
            let id = HeldId::from_bytes([1; 16]);
            let session = HeldSession {
                id,
                secret: Secret::from_bytes([0; 32]),
                size: None,
                client: [0; 16],
                profile: None,
            };
            let began = tokio::time::Instant::now();
            let mut stream = attach_later(holders.dial(id, socket), session);
            let mut words = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = stream.events.recv().await {
                    match event {
                        crate::ports::TerminalEvent::Repaint(crate::ports::Repaint::Bytes(
                            bytes,
                        )) => words.extend(bytes),
                        crate::ports::TerminalEvent::Lost => break,
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            assert!(began.elapsed() >= Duration::from_secs(1));
            assert!(host.0.lists.load(Ordering::SeqCst) >= 3);
            let words = String::from_utf8(words).unwrap();
            assert!(words.contains("4711"), "{words}");
            drop(stream);
            tokio::task::yield_now().await;
            assert_eq!(host.0.forgets.load(Ordering::SeqCst), 0);
        }
    }

    /// The host is removed from the app while a session starts on it.
    #[tokio::test]
    async fn a_late_answer_does_not_bring_back_a_session_of_a_removed_host() {
        for when in ["before the answer", "while it is saved", "after that"] {
            let host = FakeHost::new(None, &[]);
            let store = Arc::new(PausedStore::default());
            store.go(true);
            let shells = shells(Arc::new(host.clone()), &store);
            let saved = saved_host();
            let opening = tokio::spawn({
                let (shells, saved, host) = (shells.clone(), saved.clone(), host.clone());
                async move {
                    let id = SessionId::new(u128::from_be_bytes([1; 16]));
                    let options = SessionOptions::default();
                    let (size, note) = (TerminalSize::default(), HeldNote::default());
                    let opened = shells
                        .open(id, &saved, Arc::new(host), &options, size, &note)
                        .await;
                    opened
                        .map(|_| ())
                        .map_err(|why| matches!(why, NotKept::Failed(_)))
                }
            });
            store.saving.notified().await;
            host.0.launching.notified().await;
            assert_eq!(store.ending(), Some(false), "{when}: it is written down");
            let remove = async || shells.removing(&saved.id).await.end().await;
            let opened = match when {
                "before the answer" => {
                    assert_eq!(remove().await, 0, "{when}");
                    host.0.launched.notify_one();
                    let opened = opening.await.unwrap();
                    assert_eq!(opened, Err(true), "{when}: nobody attaches");
                    opened
                }
                "while it is saved" => {
                    store.go(false);
                    host.0.launched.notify_one();
                    store.saving.notified().await;
                    let (left, ()) = tokio::join!(remove(), async {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        store.go(true);
                    });
                    assert_eq!(left, 0, "{when}");
                    opening.await.unwrap()
                }
                _ => {
                    host.0.launched.notify_one();
                    let opened = opening.await.unwrap();
                    assert_eq!(remove().await, 0, "{when}");
                    opened
                }
            };
            assert!(opened.is_err(), "{when}");
            // What ends it in the background may still be removing the record.
            let writing = shells.writing(&HeldId::from_bytes([1; 16]).to_string());
            drop(writing.lock().await);
            assert!(shells.known().is_empty(), "{when}");
            assert_eq!(store.load().unwrap(), [], "{when}");
        }
    }

    #[tokio::test]
    async fn a_late_answer_does_not_undo_the_wish_to_end_a_session() {
        let store = Arc::new(PausedStore::default());
        store.go(true);
        let shells = shells(Arc::new(NoLinks), &store);
        let id = HeldId::from_bytes([1; 16]);
        let record = HostSession::new(id, &saved_host(), &HeldNote::default());
        shells.save(record).await.unwrap();
        assert!(shells.mark_ending(id).await);
        assert!(shells.note_socket(id, "/h/one.sock").await);
        let saved = store.load().unwrap().remove(0);
        assert_eq!(
            (saved.ending, saved.socket.as_deref()),
            (true, Some("/h/one.sock"))
        );
    }

    #[tokio::test]
    async fn a_host_removed_while_giving_up_does_not_return() {
        let store = Arc::new(PausedStore::default());
        let shells = shells(Arc::new(NoLinks), &store);
        let (id, host) = (HeldId::from_bytes([1; 16]), saved_host());
        let mut record = HostSession::new(id, &host, &HeldNote::default());
        record.ending = true;
        shells.known().push(record.clone());
        store.records.lock().unwrap().push(record);
        let giving_up = tokio::spawn({
            let shells = shells.clone();
            async move { shells.give_up(id).await }
        });
        store.saving.notified().await;
        let forgetting = tokio::spawn({
            let shells = shells.clone();
            async move { shells.forget(id).await }
        });
        // The save has the session's lock until it is through, and a removal
        // takes that first.
        let writing = shells.writing(&id.to_string());
        assert!(writing.try_lock().is_err());
        store.go(true);
        giving_up.await.unwrap();
        forgetting.await.unwrap();
        assert!(shells.known().is_empty());
        assert!(
            store.load().unwrap().is_empty(),
            "a later restore sees no session"
        );
        // A give-up that starts after removal must also leave it absent.
        shells.give_up(id).await;
        assert_eq!(store.load().unwrap(), []);
    }
}
