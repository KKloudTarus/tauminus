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
    AdmissionFence, BoxFuture, ConnectError, HeldNote, KeptState, QueueFence, ScreenModel,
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
    /// The folder where discovery found it, once that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// The saved folder was positively identified and its write reached disk.
    #[serde(default)]
    pub folder_confirmed: bool,
    /// The release of the helper that started it. This app may have a newer
    /// one that is not on the host yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper: Option<String>,
    #[serde(default)]
    pub note: HeldNote,
    /// The user ended it while the host was away.
    #[serde(default)]
    pub ending: bool,
    /// It was ended automatically; stopping it must keep any survivor warning.
    #[serde(default)]
    pub automatic: bool,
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
            folder: None,
            folder_confirmed: false,
            helper: Some(HELPER_VERSION.to_owned()),
            note: note.clone(),
            ending: false,
            automatic: false,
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
    /// One host lookup of a session at a time: each withdraws the confirmation
    /// of its folder, which another one would take for an unknown folder.
    lookups: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    /// Folders learned in memory whose write did not reach the disk (yet).
    unsaved_folders: Mutex<HashSet<HeldId>>,
    /// The sessions this run opened itself. A row of an earlier run that has no
    /// folder may have lost it, so only these can be over without one.
    opened: Mutex<HashSet<HeldId>>,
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
            lookups: Mutex::default(),
            unsaved_folders: Mutex::default(),
            opened: Mutex::default(),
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
        self.opened().insert(id);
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
        let dial = self.dial(&holders, id, Some(waiting.socket), None);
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
                self.end_later(id, &host.id, false).await;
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
                let automatic = record.automatic;
                self.known().push(record);
                self.end_later(id, &host.id, automatic).await;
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
                        lost: true,
                        ..SessionEnd::default()
                    };
                    sessions.keep_ended(slot, meta, words, end, None);
                    continue;
                }
            };
            let holders = HostHolders::new(self.way(&host.id, None, record.helper.clone()));
            let dial = self.dial(&holders, id, record.socket, record.folder);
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

    fn dial(
        &self,
        holders: &HostHolders,
        id: HeldId,
        socket: Option<String>,
        folder: Option<String>,
    ) -> Arc<Kept> {
        Arc::new(Kept {
            dial: holders.dial_in(id, socket, folder),
            shells: Arc::downgrade(&self.0),
            retrying: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    async fn remember_folder(&self, id: HeldId, folder: String) -> bool {
        self.write_folder(id, folder, true).await
    }

    /// Takes back on disk that the known folder is confirmed, before the host
    /// is asked: its answer may name another one, and saving that may fail.
    /// Returns the folder when it was confirmed. A session known by its socket
    /// alone has the folder of that, which is written down with it.
    ///
    /// # Errors
    /// It is still confirmed on disk, so the host must not be asked.
    async fn suspend_folder(&self, id: HeldId) -> Result<Option<String>, String> {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        let (record, previous) = {
            let mut known = self.known();
            let Some(record) = known.iter_mut().find(|one| one.id == name) else {
                return Ok(None);
            };
            let previous = (record.folder.clone(), record.folder_confirmed);
            if record.folder.is_none() {
                record.folder = folder_of_socket(record.socket.as_deref());
            } else if !record.folder_confirmed {
                return Ok(None);
            }
            if record.folder.is_none() {
                return Ok(None);
            }
            record.folder_confirmed = false;
            (record.clone(), previous)
        };
        let folder = record.folder.clone();
        self.save_under_lock(record, writing, move |shared, saved| {
            if saved {
                shared
                    .unsaved_folders
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
            } else if let Some(record) = shared
                .known
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter_mut()
                .find(|one| one.id == name)
            {
                (record.folder, record.folder_confirmed) = previous;
            }
        })
        .await?;
        Ok(folder)
    }

    /// Gives back what [`suspend_folder`](Self::suspend_folder) took, unless
    /// the session was found in another folder meanwhile.
    async fn restore_folder(&self, id: HeldId, folder: String) {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        if self.folder_is(id, Some(&folder)) {
            self.write_folder_under_lock(id, folder, true, writing)
                .await;
        }
    }

    fn folder_is(&self, id: HeldId, folder: Option<&str>) -> bool {
        let name = id.to_string();
        let known = self.known();
        known
            .iter()
            .any(|one| one.id == name && one.folder.as_deref() == folder)
    }

    /// Saves an observed folder without claiming it can prove absence alone.
    async fn remember_folder_unconfirmed(&self, id: HeldId, folder: String) -> bool {
        self.write_folder(id, folder, false).await
    }

    async fn write_folder(&self, id: HeldId, folder: String, confirmed: bool) -> bool {
        let writing = self.writing(&id.to_string()).lock_owned().await;
        self.write_folder_under_lock(id, folder, confirmed, writing)
            .await
    }

    async fn write_folder_under_lock(
        &self,
        id: HeldId,
        folder: String,
        confirmed: bool,
        writing: tokio::sync::OwnedMutexGuard<()>,
    ) -> bool {
        let name = id.to_string();
        let record = {
            let mut known = self.known();
            let Some(record) = known.iter_mut().find(|one| one.id == name) else {
                return true;
            };
            let mut unsaved = self
                .0
                .unsaved_folders
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let same = record.folder.as_ref() == Some(&folder);
            if same && record.folder_confirmed == confirmed && !unsaved.contains(&id) {
                return true;
            }
            // Until the disk has it, nothing may take the folder as confirmed.
            unsaved.insert(id);
            record.folder = Some(folder);
            record.folder_confirmed = confirmed;
            record.clone()
        };
        let saved = self
            .save_under_lock(record, writing, move |shared, saved| {
                if saved {
                    shared
                        .unsaved_folders
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                }
            })
            .await;
        if let Err(why) = &saved {
            warn!(%id, why, "a session's folder is not written down");
        }
        saved.is_ok()
    }

    /// A retry must not resurrect an older folder or confirm an ending row.
    /// Check under the writer lock also used by ending and removal.
    async fn retry_discovered_folder(&self, id: HeldId, folder: String) -> bool {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        let pending = {
            let known = self.known();
            let unsaved = self
                .0
                .unsaved_folders
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            known.iter().any(|row| {
                row.id == name
                    && !row.ending
                    && row.folder.as_ref() == Some(&folder)
                    && unsaved.contains(&id)
            })
        };
        if !pending {
            return true;
        }
        self.write_folder_under_lock(id, folder, true, writing)
            .await
    }

    #[cfg(test)]
    fn folder_confirmed(&self, id: HeldId, folder: Option<&str>) -> bool {
        let name = id.to_string();
        let known = self.known();
        let Some(record) = known.iter().find(|one| one.id == name) else {
            return false;
        };
        let unsaved = self
            .0
            .unsaved_folders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&id);
        !unsaved && record.folder_confirmed && record.folder.as_deref() == folder
    }

    /// Whether this run opened it and no answer said where it is yet. Nobody
    /// attached to it, so nothing runs in it.
    fn never_answered(&self, id: HeldId) -> bool {
        let name = id.to_string();
        let fresh = self
            .known()
            .iter()
            .any(|one| one.id == name && one.folder.is_none() && one.socket.is_none());
        fresh && self.opened().contains(&id)
    }

    /// Where it is by now. Another lookup may have found it since a caller
    /// copied its row.
    fn folder_of(&self, id: HeldId) -> Option<String> {
        let name = id.to_string();
        let known = self.known();
        known.iter().find(|one| one.id == name)?.folder.clone()
    }

    fn opened(&self) -> std::sync::MutexGuard<'_, HashSet<HeldId>> {
        self.0.opened.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Vec<HostSession>> {
        self.0.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn writing(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Self::lock_of(&self.0.writing, id)
    }

    fn lookup(&self, id: HeldId) -> Arc<tokio::sync::Mutex<()>> {
        Self::lock_of(&self.0.lookups, &id.to_string())
    }

    fn lock_of(
        locks: &Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
        id: &str,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = locks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    fn knows(&self, id: HeldId) -> bool {
        let name = id.to_string();
        self.known().iter().any(|one| one.id == name)
    }

    async fn save(&self, record: HostSession) -> Result<(), String> {
        let writing = self.writing(&record.id).lock_owned().await;
        self.save_under_lock(record, writing, |_, _| {}).await
    }

    /// The caller holds `writing` through the in-memory and store changes.
    /// `outcome` runs in the blocking writer before that ownership is released.
    async fn save_under_lock<F>(
        &self,
        record: HostSession,
        writing: tokio::sync::OwnedMutexGuard<()>,
        outcome: F,
    ) -> Result<(), String>
    where
        F: FnOnce(&Shared, bool) + Send + 'static,
    {
        let name = record.id.clone();
        {
            let mut known = self.known();
            known.retain(|one| one.id != name);
            known.push(record.clone());
        }
        let store = Arc::clone(&self.0.store);
        let shared = Arc::clone(&self.0);
        blocking(move || {
            let _writing = writing;
            let saved = store
                .save(&record)
                .map_err(|error| format!("the session could not be written down: {error}"));
            outcome(&shared, saved.is_ok());
            saved
        })
        .await?
    }

    async fn forget(&self, id: HeldId) {
        if let Err(why) = self.remove(id).await {
            warn!(%id, %why, "a session's record stays");
        }
    }

    async fn remove(&self, id: HeldId) -> Result<(), String> {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        self.known().retain(|one| one.id != name);
        self.opened().remove(&id);
        self.0
            .unsaved_folders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        let store = Arc::clone(&self.0.store);
        let removed = blocking(move || {
            let _writing = writing;
            store.remove(&name)
        })
        .await?;
        removed.map_err(|error| format!("the session's record stays: {error}"))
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
        // The helper just created this socket for this session: its parent is
        // positive folder evidence, even before the first inventory lookup.
        if let Some((folder, _)) = socket.rsplit_once('/') {
            record.folder = Some(folder.to_owned());
            record.folder_confirmed = true;
        }
        let saved = self.save_under_lock(record, writing, move |shared, saved| {
            if !saved {
                // The next connection writes the folder down.
                shared
                    .unsaved_folders
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id);
            }
        });
        if let Err(why) = saved.await {
            debug!(%id, why, "the socket of a session is asked for again later");
        }
        true
    }

    /// Writes down that the session is to end, so that a later run of the app
    /// sees to it if this one cannot. False when nothing is known of it.
    async fn mark_ending(&self, id: HeldId, automatic: bool) -> bool {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        let (changed, previous) = {
            let mut known = self.known();
            let Some(record) = known.iter_mut().find(|one| one.id == name) else {
                return false;
            };
            let previous = (record.ending, record.automatic);
            let first = !std::mem::replace(&mut record.ending, true);
            // The first close owns the pending discovery. A later close only
            // closes its tab; it cannot turn an unread survivor into permission
            // to stop it. An ordinary explicit close still starts as false.
            let changed = if first {
                record.automatic = automatic;
                true
            } else {
                false
            };
            // The folder stays confirmed: each lookup withdraws that itself.
            (changed, previous)
        };
        if changed {
            let record = self.known().iter().find(|one| one.id == name).cloned();
            let Some(record) = record else { return true };
            let rollback = name.clone();
            let saved = self
                .save_under_lock(record, writing, move |shared, saved| {
                    if saved {
                        // The whole record is on disk, with its folder.
                        shared
                            .unsaved_folders
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                    } else if let Some(record) = shared
                        .known
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .iter_mut()
                        .find(|one| one.id == rollback)
                    {
                        (record.ending, record.automatic) = previous;
                    }
                })
                .await;
            if let Err(why) = saved {
                warn!(%id, why, "a session is only ended while this app runs");
                return false;
            }
        }
        true
    }

    /// A retained warning leaves its saved row not marked as ending. Only an
    /// automatic mark is cleared: an explicit close must survive this.
    async fn clear_ending(&self, id: HeldId) -> bool {
        let name = id.to_string();
        let writing = self.writing(&name).lock_owned().await;
        let record = {
            let mut known = self.known();
            let Some(record) = known.iter_mut().find(|one| one.id == name) else {
                return false;
            };
            if !record.automatic {
                return false;
            }
            record.ending = false;
            record.automatic = false;
            record.clone()
        };
        if let Err(why) = self.save_under_lock(record, writing, |_, _| {}).await {
            warn!(%id, why, "a session's ending mark is not written down");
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
            if let Err(why) = self.save_under_lock(record, writing, |_, _| {}).await {
                warn!(%id, why, "the next start tries to end the session again");
            }
        }
    }

    /// Ends a session as soon as its host can be reached, also in a later run
    /// of the app.
    async fn end_later(&self, id: HeldId, host: &HostId, automatic: bool) {
        if !self.mark_ending(id, automatic).await {
            return;
        }
        let new = {
            let ending = self.0.ending.lock();
            ending.unwrap_or_else(PoisonError::into_inner).insert(id)
        };
        if new {
            let name = id.to_string();
            let record = self.known().iter().find(|one| one.id == name).cloned();
            let (older, socket, folder) = record.map_or((None, None, None), |one| {
                let folder = one
                    .folder
                    .or_else(|| folder_of_socket(one.socket.as_deref()));
                (one.helper, one.socket, folder)
            });
            let holders = HostHolders::new(self.way(host, None, older));
            tokio::spawn(end_with(
                Arc::downgrade(&self.0),
                holders,
                id,
                socket,
                folder,
                automatic,
            ));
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
            let weak = Arc::downgrade(&shells.0);
            let socket = record.socket;
            let mut folder = record
                .folder
                .or_else(|| folder_of_socket(socket.as_deref()));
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
                        let Err(why) =
                            end_attempt(&weak, &holders, id, socket.as_deref(), &mut folder).await
                        else {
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
            tokio::spawn(async move { shells.end_later(id, &host, false).await });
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
    #[error("the host's folder is not confirmed")]
    UnconfirmedAbsence,
    #[error("{0}")]
    Other(String),
}

impl NotEnded {
    /// How often in a row the host has refused by now.
    fn refused(&self, before: u32) -> u32 {
        match self {
            Self::Refused => before + 1,
            Self::Other(_) | Self::UnconfirmedAbsence => 0,
        }
    }
}

impl From<String> for NotEnded {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

fn folder_of_socket(socket: Option<&str>) -> Option<String> {
    socket
        .and_then(|path| path.rsplit_once('/'))
        .map(|(folder, _)| folder.to_owned())
}

/// Tries until the session is over on its host.
#[cfg(test)]
async fn end(
    shells: Weak<Shared>,
    holders: HostHolders,
    id: HeldId,
    socket: Option<String>,
    folder: Option<String>,
) {
    end_with(shells, holders, id, socket, folder, false).await;
}

/// What one try to end a session left.
enum EndResult {
    Ended,
    KeptWarning,
}

fn ending_done(shells: &Weak<Shared>, id: HeldId) {
    if let Some(shared) = shells.upgrade() {
        shared
            .ending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }
}

async fn end_with(
    shells: Weak<Shared>,
    holders: HostHolders,
    id: HeldId,
    socket: Option<String>,
    folder: Option<String>,
    automatic: bool,
) {
    let (mut wait, mut refused) = (SOONEST, 0u32);
    let mut unconfirmed = super::UnconfirmedAbsence::default();
    let name = id.to_string();
    let mut folder = folder.or_else(|| folder_of_socket(socket.as_deref()));
    loop {
        let latest = shells.upgrade().and_then(|shared| {
            let host = HostShells(shared);
            let known = host.known();
            known
                .iter()
                .find(|one| one.id == name)
                .map(|one| one.automatic)
        });
        let automatic = latest.unwrap_or(automatic);
        let offer_warning;
        match end_attempt_with(
            &shells,
            &holders,
            id,
            socket.as_deref(),
            &mut folder,
            automatic,
        )
        .await
        {
            Ok(EndResult::Ended) => {
                info!(%id, "ended a session on a host that was away");
                if let Some(shells) = shells.upgrade() {
                    HostShells(shells).forget(id).await;
                }
                ending_done(&shells, id);
                return;
            }
            Ok(EndResult::KeptWarning) => {
                info!(%id, "kept a survivor warning after an automatic close");
                ending_done(&shells, id);
                let still_ending = shells.upgrade().is_some_and(|shared| {
                    let host = HostShells(shared);
                    let known = host.known();
                    known
                        .iter()
                        .find(|one| one.id == name)
                        .is_some_and(|one| one.ending)
                });
                if still_ending {
                    let claimed = shells.upgrade().is_some_and(|shared| {
                        shared
                            .ending
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(id)
                    });
                    if claimed {
                        continue;
                    }
                }
                return;
            }
            Err(why) => {
                debug!(%id, %why, "a session on a host is not ended yet");
                refused = why.refused(refused);
                // A failed, partial or unrelated answer resets the series:
                // it cannot bridge uncertainty across a changing host home.
                offer_warning = unconfirmed.observe(matches!(why, NotEnded::UnconfirmedAbsence));
            }
        }
        if refused == GIVE_UP || offer_warning {
            warn!(%id, "a session on a host cannot be ended, the next start of the app says so");
            if let Some(shells) = shells.upgrade() {
                HostShells(shells).give_up(id).await;
            }
            ending_done(&shells, id);
            return;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LATEST);
        let known = shells.upgrade().map(HostShells);
        if !known.is_some_and(|shells| shells.known().iter().any(|one| one.id == name)) {
            ending_done(&shells, id);
            return;
        }
    }
}

/// The attempt ends here, and the session was last seen in `folder`: a later
/// list of it without the session means that it is over.
async fn confirm_folder(shells: &Weak<Shared>, id: HeldId, folder: Option<&str>) {
    if let Some(folder) = folder
        && let Some(shells) = shells.upgrade()
    {
        let _ = HostShells(shells)
            .remember_folder(id, folder.to_owned())
            .await;
    }
}

/// One try to end the session and clear what is left of it. Fine when there
/// is none, if the host could know: it listened at `socket` or in `folder`.
async fn end_attempt(
    shells: &Weak<Shared>,
    holders: &HostHolders,
    id: HeldId,
    socket: Option<&str>,
    folder: &mut Option<String>,
) -> Result<(), String> {
    let _ = end_attempt_with(shells, holders, id, socket, folder, false)
        .await
        .map_err(|why| why.to_string())?;
    Ok(())
}

/// The attempt, and then what it leaves of the folder's confirmation.
async fn end_attempt_with(
    shells: &Weak<Shared>,
    holders: &HostHolders,
    id: HeldId,
    socket: Option<&str>,
    folder: &mut Option<String>,
    automatic: bool,
) -> Result<EndResult, NotEnded> {
    // A host that is away costs no write.
    holders.reached().await?;
    let lookup = shells.upgrade().map(|shells| HostShells(shells).lookup(id));
    let _lookup = match lookup {
        Some(lookup) => Some(lookup.lock_owned().await),
        None => None,
    };
    let mut suspended = match shells.upgrade().map(HostShells) {
        // Another attempt was here first, and nothing is left to end.
        Some(shells) if !shells.knows(id) => return Ok(EndResult::Ended),
        Some(shells) => {
            let suspended = shells.suspend_folder(id).await?;
            if let Some(current) = shells.folder_of(id) {
                *folder = Some(current);
            }
            suspended
        }
        None => None,
    };
    let result = end_suspended(
        shells,
        holders,
        id,
        socket,
        folder,
        automatic,
        &mut suspended,
    )
    .await;
    // No list named a folder for the session, so what was known still holds.
    if let Some(folder) = suspended
        && let Some(shells) = shells.upgrade()
    {
        HostShells(shells).restore_folder(id, folder).await;
    }
    result
}

/// `suspended` is the folder whose confirmation was taken back for this
/// attempt. It becomes `None` once a list shows the session in a folder.
#[expect(
    clippy::too_many_lines,
    reason = "one close attempt checks folder authority before and after remote effects"
)]
async fn end_suspended(
    shells: &Weak<Shared>,
    holders: &HostHolders,
    id: HeldId,
    socket: Option<&str>,
    folder: &mut Option<String>,
    automatic: bool,
    suspended: &mut Option<String>,
) -> Result<EndResult, NotEnded> {
    let list = holders.listed().await?;
    let (more, sure) = (list.more, list.lost_is_over);
    // An explicit stop can check a partial omission. Automatic cleanup must
    // discover the session first: stop can also terminate an unread survivor.
    let covered = list.covers_with(socket, folder.as_deref())
        || (more && list.same_folder(socket, folder.as_deref()));
    let seen = (list.place.as_ref())
        .filter(|(_, missing)| !missing)
        .map(|(folder, _)| folder.clone());
    let first = list.find(id);
    let mut confirmed = suspended.is_some()
        && *suspended == *folder
        && shells
            .upgrade()
            .is_some_and(|shells| HostShells(shells).folder_is(id, folder.as_deref()));
    let mut observed = false;
    // Only a list that has the session tells which folder is its own.
    if first.is_some()
        && let Some(seen) = seen
    {
        *folder = Some(seen.clone());
        observed = true;
        *suspended = None;
        let saved = if let Some(shells) = shells.upgrade() {
            HostShells(shells)
                .remember_folder_unconfirmed(id, seen)
                .await
        } else {
            false
        };
        if !saved {
            // Nothing was asked of it yet, so its absence there tells that it
            // is over.
            confirm_folder(shells, id, folder.as_deref()).await;
            return Err("the session's folder is not written down".to_owned().into());
        }
        confirmed = false;
    }
    if first.is_none() && !covered {
        return Err("the host does not have its folder".to_owned().into());
    }
    let never_answered = shells
        .upgrade()
        .is_some_and(|shells| HostShells(shells).never_answered(id));
    if first.is_none() && !confirmed && !never_answered {
        // A row without any folder keeps asking: a warning about it could not
        // be dismissed.
        if !more && folder.is_some() && list.covers_folder(folder.as_deref()) {
            return Err(NotEnded::UnconfirmedAbsence);
        }
        return Err("the host's folder is not confirmed".to_owned().into());
    }
    if first.as_ref().is_some_and(|one| one.waiting) {
        // What starts its program may still be on its way. If nothing
        // comes it ends by itself, and a later list of its folder says so.
        confirm_folder(shells, id, folder.as_deref()).await;
        return Err("nothing runs in it yet".to_owned().into());
    }
    let state = first.map(|one| one.session.state);
    if automatic && more && state.is_none() {
        return Err("the host's list may leave this session out"
            .to_owned()
            .into());
    }
    if automatic
        && matches!(
            state,
            Some(KeptState::Orphaned { .. } | KeptState::Unreadable)
        )
    {
        let kept = if let Some(shells) = shells.upgrade() {
            HostShells(shells).clear_ending(id).await
        } else {
            false
        };
        if kept {
            return Ok(EndResult::KeptWarning);
        }
    }
    let stopped = match state {
        None if !more => return Ok(EndResult::Ended),
        Some(KeptState::Ended { .. } | KeptState::Lost { .. }) => false,
        _ => match holders.stop(id).await {
            Ok(Stopped::Over) => true,
            other => {
                confirm_folder(shells, id, folder.as_deref()).await;
                return match other {
                    Ok(Stopped::Ending) => Err("it takes its time to end".to_owned().into()),
                    Ok(Stopped::Refused) => Err(NotEnded::Refused),
                    Err(why) => Err(why.into()),
                    Ok(Stopped::Over) => unreachable!(),
                };
            }
        },
    };
    // An older helper may call a session lost when it cannot read what ran,
    // and forget it without knowing. Look again before any destructive forget.
    if !sure && stopped {
        let checked = match holders.listed().await {
            Ok(checked) => checked,
            Err(why) => {
                confirm_folder(shells, id, folder.as_deref()).await;
                return Err(why.into());
            }
        };
        let seen = (checked.place.as_ref())
            .filter(|(_, missing)| !missing)
            .map(|(folder, _)| folder.clone());
        let state = checked.find(id).map(|one| one.session.state);
        if state.is_some()
            && let Some(seen) = seen
        {
            *folder = Some(seen.clone());
            observed = true;
            *suspended = None;
            confirmed = false;
            let saved = if let Some(shells) = shells.upgrade() {
                HostShells(shells)
                    .remember_folder_unconfirmed(id, seen)
                    .await
            } else {
                false
            };
            if !saved {
                return Err("the session's folder is not written down".to_owned().into());
            }
        }
        if !checked.covers_with(socket, folder.as_deref())
            || !checked.covers_folder(folder.as_deref())
        {
            if observed {
                confirm_folder(shells, id, folder.as_deref()).await;
            }
            return Err("the host does not have its folder".to_owned().into());
        }
        match state {
            None | Some(KeptState::Ended { .. } | KeptState::Lost { .. }) => {}
            // Its folder stays unconfirmed: such a helper may forget the
            // session, and then its absence tells nothing.
            Some(_) => return Err(NotEnded::Refused),
        }
    }
    holders.forget(id, false).await;
    let listed = match holders.listed().await {
        Ok(listed) => listed,
        Err(why) => {
            // It is over by now, and nothing showed it in another folder.
            confirm_folder(shells, id, folder.as_deref()).await;
            return Err(why.into());
        }
    };
    let seen = listed
        .place
        .as_ref()
        .filter(|(_, missing)| !missing)
        .map(|(folder, _)| folder.clone());
    let found = listed.find(id);
    let state = found.map(|one| one.session.state);
    // A positive match is saved before the coverage check, as on the first list.
    if state.is_some()
        && let Some(seen) = seen
    {
        *folder = Some(seen.clone());
        observed = true;
        *suspended = None;
        let saved = if let Some(shells) = shells.upgrade() {
            HostShells(shells).remember_folder(id, seen).await
        } else {
            false
        };
        if !saved {
            return Err("the session's folder is not written down".to_owned().into());
        }
        confirmed = true;
    }
    // What a helper that can tell said of the session also holds when a partial
    // list leaves it out.
    let covered = listed.covers_with(socket, folder.as_deref())
        || (sure && listed.same_folder(socket, folder.as_deref()));
    if !covered {
        // A different folder says nothing about the folder just observed.
        if observed {
            confirm_folder(shells, id, folder.as_deref()).await;
        }
        return Err("the host does not have its folder".to_owned().into());
    }
    // A helper that cannot tell whether the session is over is not trusted to
    // confirm that it ended.
    if !sure
        && matches!(
            state,
            Some(KeptState::Orphaned { pid: None } | KeptState::Unreadable)
        )
    {
        return Err(NotEnded::Refused);
    }
    if matches!(
        state,
        Some(
            KeptState::Here
                | KeptState::Unreachable
                | KeptState::Unreadable
                | KeptState::Orphaned { .. }
        )
    ) {
        return Err("it still runs".to_owned().into());
    }
    if folder.is_some() && !confirmed && !observed && !never_answered {
        return Err("the host's folder is not confirmed".to_owned().into());
    }
    Ok(EndResult::Ended)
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
#[derive(Clone)]
struct Kept {
    dial: Arc<HostDial>,
    shells: Weak<Shared>,
    retrying: Arc<std::sync::atomic::AtomicBool>,
}

/// A host is asked for a session whose folder is not confirmed meanwhile. What
/// comes of that is written down also when nobody waits for the answer any
/// more, as when the user closes the tab.
struct Lookup {
    kept: Kept,
    previous: Option<String>,
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Lookup {
    async fn done(mut self) {
        self.kept.save_lookup(self.previous.clone()).await;
        self.turn = None;
    }
}

impl Drop for Lookup {
    fn drop(&mut self) {
        let Some(turn) = self.turn.take() else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (kept, previous) = (self.kept.clone(), self.previous.take());
        runtime.spawn(async move {
            kept.save_lookup(previous).await;
            drop(turn);
        });
    }
}

impl Kept {
    fn shells(&self) -> Option<HostShells> {
        self.shells.upgrade().map(HostShells)
    }

    /// Its turn to ask the host. Waits for no answer of the host while others
    /// wait for their turn, when the host is away.
    async fn begin_lookup(&self) -> Result<Lookup, String> {
        self.dial.holders.reached().await?;
        let Some(shells) = self.shells() else {
            return Err("the saved host session is no longer available".into());
        };
        let turn = shells.lookup(self.dial.id()).lock_owned().await;
        drop(shells);
        let kept = self.clone();
        // A task, so that a close in between does not lose what was withdrawn.
        let begun = tokio::spawn(async move {
            let previous = kept.prepare_lookup().await?;
            Ok(Lookup {
                kept,
                previous,
                turn: Some(turn),
            })
        });
        begun
            .await
            .map_err(|error| format!("the lookup did not begin: {error}"))?
    }

    /// Revoke absence authority durably before discovery can reveal a move.
    async fn prepare_lookup(&self) -> Result<Option<String>, String> {
        let Some(shells) = self.shells() else {
            return Err("the saved host session is no longer available".into());
        };
        let previous = shells.suspend_folder(self.dial.id()).await?;
        if let Some(folder) = &previous {
            self.dial.assume_folder(folder);
        }
        *self
            .dial
            .identified
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.dial.absence_confirmed.store(
            previous.as_deref() == self.dial.folder().as_deref() && previous.is_some(),
            std::sync::atomic::Ordering::Release,
        );
        Ok(previous)
    }

    async fn save_lookup(&self, previous: Option<String>) {
        let Some(shells) = self.shells() else { return };
        if let Some(folder) = self.dial.identified_folder() {
            if !shells.remember_folder(self.dial.id(), folder).await {
                self.retry_folder();
            }
        } else if let Some(folder) = previous {
            shells.restore_folder(self.dial.id(), folder).await;
        }
    }

    /// Discovery may have succeeded while storage was full. Retry without
    /// retaining the stream, so a connected session need not reconnect to save.
    fn retry_folder(&self) {
        use std::sync::atomic::Ordering;
        if self.retrying.swap(true, Ordering::AcqRel) {
            return;
        }
        let retrying = Arc::clone(&self.retrying);
        let dial = Arc::downgrade(&self.dial);
        let shells = self.shells.clone();
        tokio::spawn(async move {
            let mut wait = SOONEST;
            loop {
                tokio::time::sleep(wait).await;
                let (Some(dial), Some(shells)) = (dial.upgrade(), shells.upgrade()) else {
                    retrying.store(false, Ordering::Release);
                    return;
                };
                let shells = HostShells(shells);
                let _turn = shells.lookup(dial.id()).lock_owned().await;
                let Some(folder) = dial.identified_folder() else {
                    retrying.store(false, Ordering::Release);
                    return;
                };
                if shells.retry_discovered_folder(dial.id(), folder).await {
                    retrying.store(false, Ordering::Release);
                    return;
                }
                wait = (wait * 2).min(LATEST);
            }
        });
    }
}

impl HolderDial for Kept {
    fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
        Box::pin(async move {
            let series = self.dial.take_unconfirmed();
            if let Some(stream) = self.dial.direct_known().await? {
                if let Some(shells) = self.shells() {
                    let _turn = shells.lookup(self.dial.id()).lock_owned().await;
                    self.save_lookup(None).await;
                }
                return Ok(Dialled { stream, process: 0 });
            }
            let lookup = self.begin_lookup().await.map_err(super::down)?;
            let result = self
                .dial
                .connect_listed(series)
                .await
                .map(|stream| Dialled { stream, process: 0 });
            lookup.done().await;
            result
        })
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

    /// What finds the warning again goes only once the host let go of it.
    fn clear_confirmed(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.dial.clear_confirmed().await?;
            match self.shells() {
                Some(shells) => shells.remove(self.dial.id()).await,
                None => Ok(()),
            }
        })
    }

    fn orphan(&self) -> BoxFuture<'_, Result<Option<u32>, String>> {
        Box::pin(async move {
            let lookup = self.begin_lookup().await?;
            let found = self.dial.orphan().await;
            lookup.done().await;
            found
        })
    }

    fn known_orphan(&self) -> Result<Option<u32>, String> {
        self.dial.known_orphan()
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
                shells.mark_ending(self.dial.id(), false).await;
            }
        })
    }

    fn closing(&self, preserve_recovery: bool) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(shells) = self.shells() {
                shells.mark_ending(self.dial.id(), preserve_recovery).await;
            }
        })
    }

    fn keep_recovery(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(shells) = self.shells() {
                shells.clear_ending(self.dial.id()).await;
            }
        })
    }

    fn end_later(&self) -> BoxFuture<'_, bool> {
        self.end_later_for(false)
    }

    fn end_later_for(&self, preserve_recovery: bool) -> BoxFuture<'_, bool> {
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
            shells.end_later(id, &host, preserve_recovery).await;
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{scripted, whole};
    use super::*;
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt as _;

    struct ScriptedHost {
        reachable: bool,
        replies: Mutex<std::collections::VecDeque<(&'static str, String)>>,
        stall: Mutex<Option<&'static str>>,
        /// When each command came, and whether it got no answer.
        asks: Mutex<Vec<(tokio::time::Instant, bool)>>,
        gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
        asked: Option<Arc<tokio::sync::Notify>>,
    }

    impl ScriptedHost {
        fn new(replies: Vec<(&'static str, String)>) -> Self {
            Self {
                reachable: false,
                replies: Mutex::new(replies.into()),
                stall: Mutex::default(),
                asks: Mutex::default(),
                gate: Mutex::default(),
                asked: None,
            }
        }

        fn gated(
            replies: Vec<(&'static str, String)>,
            gate: Arc<tokio::sync::Notify>,
            asked: Arc<tokio::sync::Notify>,
        ) -> Self {
            Self {
                reachable: false,
                replies: Mutex::new(replies.into()),
                stall: Mutex::default(),
                asks: Mutex::default(),
                gate: Mutex::new(Some(gate)),
                asked: Some(asked),
            }
        }
    }

    impl SshConnection for ScriptedHost {
        fn open_socket<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Box<dyn crate::held::Duplex>, crate::ports::SocketError>>
        {
            Box::pin(async move {
                if !self.reachable {
                    return Err(crate::ports::SocketError::Refused);
                }
                let (reader, _writer) = tokio::io::duplex(4096);
                Ok(Box::new(reader) as Box<dyn crate::held::Duplex>)
            })
        }

        fn open_pipe<'a>(
            &'a self,
            command: &'a str,
        ) -> BoxFuture<'a, Result<Box<dyn crate::held::Duplex>, ConnectError>> {
            let (expected, text) = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("an expected command");
            assert!(command.contains(expected), "{command}");
            if expected == "hold-forget " {
                assert!(!command.contains(super::super::TOLD), "{command}");
            }
            if let Some(asked) = &self.asked {
                asked.notify_one();
            }
            let gate = self.gate.lock().unwrap().take();
            let stalled = {
                let mut stall = self.stall.lock().unwrap();
                if *stall == Some(expected) {
                    stall.take();
                    true
                } else {
                    false
                }
            };
            let now = tokio::time::Instant::now();
            self.asks.lock().unwrap().push((now, stalled));
            Box::pin(async move {
                let (reader, mut writer) = tokio::io::duplex(4096);
                tokio::spawn(async move {
                    if stalled {
                        std::future::pending::<()>().await;
                    }
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                    writer.write_all(text.as_bytes()).await.unwrap();
                });
                Ok(Box::new(reader) as Box<dyn crate::held::Duplex>)
            })
        }

        fn open_shell<'a>(
            &'a self,
            _: TerminalSize,
            _: &'a SessionOptions,
        ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
            Box::pin(async { unreachable!("no shell is opened") })
        }

        fn start_forward<'a>(
            &'a self,
            _: &'a tauminus_domain::Forward,
        ) -> BoxFuture<'a, Result<crate::ports::ForwardHandle, crate::ports::TunnelError>> {
            Box::pin(async { unreachable!("no forward is opened") })
        }

        fn open_sftp(
            &self,
        ) -> BoxFuture<'_, Result<Arc<dyn crate::ports::SftpPort>, ConnectError>> {
            Box::pin(async { unreachable!("no file is opened") })
        }

        fn is_open(&self) -> bool {
            true
        }

        fn closed(&self) -> BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
    }

    struct ScriptedLinks(Arc<ScriptedHost>);

    impl HostLinks for ScriptedLinks {
        fn link<'a>(
            &'a self,
            _: &'a HostId,
        ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, String>> {
            let host = Arc::clone(&self.0);
            Box::pin(async move { Ok(host as Arc<dyn SshConnection>) })
        }

        fn helper<'a>(
            &'a self,
            _: &'a HostId,
            _: Option<&'a Arc<dyn SshConnection>>,
        ) -> BoxFuture<'a, Result<String, NoHelper>> {
            Box::pin(async { Ok("/guard".into()) })
        }

        fn older_helper<'a>(
            &'a self,
            _: &'a HostId,
            _: Option<&'a Arc<dyn SshConnection>>,
            _: &'a str,
        ) -> BoxFuture<'a, Result<String, NoHelper>> {
            Box::pin(async { Ok("/guard".into()) })
        }
    }

    fn shells_with_host(rows: Arc<Rows>, host: Arc<ScriptedHost>) -> HostShells {
        HostShells::new(
            Arc::new(ScriptedLinks(host)),
            rows,
            Arc::new(|_| Ok(Secret::from_bytes([0; 32]))),
            Arc::new(|| Ok([0; 32])),
            Arc::new(|_| Launch::HISTORY),
        )
        .unwrap()
    }

    fn scripted_shells(rows: Arc<Rows>, replies: Vec<(&'static str, String)>) -> HostShells {
        shells_with_host(rows, Arc::new(ScriptedHost::new(replies)))
    }

    async fn wait_for_row(rows: &Rows, check: impl Fn(&[HostSession]) -> bool) {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if check(&rows.load().unwrap()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the row did not settle");
    }

    fn saved_row(id: HeldId, ending: bool, automatic: bool) -> HostSession {
        let mut value = serde_json::json!({
            "id": id.to_string(),
            "host": "test",
            "user": "test",
            "address": "localhost",
            "port": 22,
            "folder": "/saved",
            "ending": ending,
        });
        if automatic {
            value["automatic"] = serde_json::Value::Bool(true);
        }
        serde_json::from_value(value).unwrap()
    }

    async fn a_silent_dismissal_keeps_its_row_until_a_confirmed_retry(legacy: bool) {
        let id = HeldId::from_bytes([29; 16]);
        let rows = Arc::new(Rows::default());
        rows.save(&saved_row(id, false, false)).unwrap();
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!(
            "{folder}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}"
        );
        let mut replies = vec![
            ("hold-list", whole(&present)),
            ("hold-list", whole(&present)),
            ("hold-list", whole(&present)),
        ];
        if legacy {
            replies.push(("hold-forget --told", super::super::FAILED.into()));
        }
        let silent = if legacy {
            "hold-forget "
        } else {
            "hold-forget --told"
        };
        replies.push((silent, whole("")));
        for remaining in [present.as_str(), folder] {
            if legacy {
                replies.push(("hold-forget --told", super::super::FAILED.into()));
                replies.push(("hold-forget ", whole("")));
            } else {
                replies.push(("hold-forget --told", whole("")));
            }
            replies.push(("hold-list", whole(remaining)));
        }
        let host = Arc::new(ScriptedHost::new(replies));
        *host.stall.lock().unwrap() = Some(silent);
        let shells = shells_with_host(rows.clone(), host.clone());
        let sessions = SessionManager::new(crate::SessionConfig::default());
        assert!(shells.restore(&sessions, None).await);
        let shown = SessionId::new(u128::from_be_bytes(*id.as_bytes()));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if sessions
                    .list()
                    .iter()
                    .any(|one| one.id == shown && one.end.is_some())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the restored orphan has a warning");
        let attached = sessions
            .attach_view(shown, Arc::new(Views::default()))
            .await
            .unwrap();
        assert!(attached.recovery);
        let saved = rows.load().unwrap();
        assert_eq!(saved.len(), 1);
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(45),
            sessions.confirm_display(shown, attached.view),
        )
        .await
        .expect("a silent helper must return a retryable error");
        assert_eq!(started.elapsed(), super::super::ANSWER);
        assert!(
            matches!(result, Err(SessionError::RecoveryRecord(why)) if why.contains("did not answer"))
        );
        assert_eq!(rows.load().unwrap(), saved);
        assert_eq!(shells.known().len(), 1);
        assert!(
            sessions
                .confirm_display(shown, attached.view)
                .await
                .is_err()
        );
        assert_eq!(
            rows.load().unwrap(),
            saved,
            "command success alone is not absence"
        );
        sessions
            .confirm_display(shown, attached.view)
            .await
            .unwrap();
        assert_eq!(rows.load().unwrap(), Vec::<HostSession>::new());
        assert!(shells.known().is_empty());
        assert!(host.replies.lock().unwrap().is_empty());
        assert_eq!(
            sessions.list().len(),
            1,
            "confirmation need not close the tab"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_told_dismissal_has_a_deadline_and_can_be_retried() {
        a_silent_dismissal_keeps_its_row_until_a_confirmed_retry(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_legacy_dismissal_has_a_deadline_and_can_be_retried() {
        a_silent_dismissal_keeps_its_row_until_a_confirmed_retry(true).await;
    }

    #[tokio::test]
    async fn an_automatic_restore_keeps_an_orphan_warning_and_clears_ending() {
        let id = HeldId::from_bytes([11; 16]);
        let rows = Arc::new(Rows::default());
        rows.save(&saved_row(id, true, true)).unwrap();
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!(
            "{folder}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}"
        );
        let shells = scripted_shells(rows.clone(), vec![("hold-list", whole(&present))]);
        let sessions = SessionManager::new(crate::session::SessionConfig::default());
        assert!(shells.restore(&sessions, None).await);
        wait_for_row(&rows, |loaded| loaded.len() == 1 && !loaded[0].ending).await;
        assert_eq!(shells.known().len(), 1);
    }

    #[tokio::test]
    async fn an_explicit_restore_still_stops_an_orphan_and_removes_its_row() {
        let id = HeldId::from_bytes([12; 16]);
        let rows = Arc::new(Rows::default());
        rows.save(&saved_row(id, true, false)).unwrap();
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!(
            "{folder}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}"
        );
        let shells = scripted_shells(
            rows.clone(),
            vec![
                ("hold-list", whole(&present)),
                ("hold-stop", whole("")),
                ("hold-forget", String::new()),
                ("hold-list", whole(folder)),
            ],
        );
        let sessions = SessionManager::new(crate::session::SessionConfig::default());
        assert!(shells.restore(&sessions, None).await);
        wait_for_row(&rows, <[HostSession]>::is_empty).await;
        assert!(shells.known().is_empty());
    }

    #[tokio::test]
    async fn an_automatic_restore_stops_a_healthy_holder_and_removes_its_row() {
        let id = HeldId::from_bytes([13; 16]);
        let rows = Arc::new(Rows::default());
        rows.save(&saved_row(id, true, true)).unwrap();
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!("{folder}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let shells = scripted_shells(
            rows.clone(),
            vec![
                ("hold-list", whole(&present)),
                ("hold-stop", whole("")),
                ("hold-forget", String::new()),
                ("hold-list", whole(folder)),
            ],
        );
        let sessions = SessionManager::new(crate::session::SessionConfig::default());
        assert!(shells.restore(&sessions, None).await);
        wait_for_row(&rows, <[HostSession]>::is_empty).await;
        assert!(shells.known().is_empty());
    }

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
    struct Rows(Mutex<Vec<HostSession>>);
    impl HostSessionStore for Rows {
        fn load(&self) -> io::Result<Vec<HostSession>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn save(&self, row: &HostSession) -> io::Result<()> {
            let mut rows = self.0.lock().unwrap();
            rows.retain(|one| one.id != row.id);
            rows.push(row.clone());
            Ok(())
        }
        fn remove(&self, id: &str) -> io::Result<()> {
            self.0.lock().unwrap().retain(|one| one.id != id);
            Ok(())
        }
        fn helped(&self) -> Vec<String> {
            Vec::new()
        }
        fn set_helped(&self, _: &[String]) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_discovered_folder_survives_for_the_next_start() {
        let id = HeldId::from_bytes([2; 16]);
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!(
            "{folder}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}"
        );
        let rows = Arc::new(Rows::default());
        let start = || {
            HostShells::new(
                Arc::new(NoLinks),
                rows.clone(),
                Arc::new(|_| Ok(Secret::from_bytes([0; 32]))),
                Arc::new(|| Ok([0; 32])),
                Arc::new(|_| Launch::HISTORY),
            )
            .unwrap()
        };
        let shells = start();
        let row = HostSession {
            id: id.to_string(),
            host: "test".into(),
            identity: None,
            user: "test".into(),
            address: "localhost".into(),
            port: 22,
            socket: None,
            folder: None,
            folder_confirmed: false,
            helper: None,
            note: HeldNote::default(),
            ending: false,
            automatic: false,
        };
        rows.save(&row).unwrap();
        shells.0.known.lock().unwrap().push(row);

        let holders = scripted(vec![("hold-list", whole(&present))]);
        let dial = shells.dial(&holders, id, None, None);
        assert!(matches!(dial.dial().await, Err(DialError::Gone)));
        assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/saved"));
        assert_eq!(shells.known()[0].folder.as_deref(), Some("/saved"));

        let saved = rows.load().unwrap().remove(0);
        let shells = start();
        shells.0.known.lock().unwrap().push(saved.clone());
        let elsewhere = r#"{"folder":"/elsewhere","missing":false,"lost_is_over":true}"#;
        let holders = scripted(vec![("hold-list", whole(elsewhere))]);
        let dial = shells.dial(&holders, id, saved.socket.clone(), saved.folder.clone());
        assert!(dial.orphan().await.is_err());
        let holders = scripted(vec![
            ("hold-forget", whole("")),
            ("hold-list", whole(elsewhere)),
        ]);
        let dial = shells.dial(&holders, id, saved.socket.clone(), saved.folder.clone());
        assert!(dial.clear_confirmed().await.is_err());
        assert_eq!(rows.load().unwrap().len(), 1);
        assert_eq!(shells.known().len(), 1);

        let holders = scripted(vec![("hold-list", whole(&present))]);
        let dial = shells.dial(&holders, id, saved.socket, saved.folder);
        assert_eq!(dial.orphan().await.unwrap(), Some(4711));
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_close_keeps_its_discovered_folder_between_attempts() {
        let id = HeldId::from_bytes([3; 16]);
        let saved = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!("{saved}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let elsewhere = r#"{"folder":"/elsewhere","missing":false,"lost_is_over":true}"#;
        let rows = Arc::new(Rows::default());
        let shells = HostShells::new(
            Arc::new(NoLinks),
            rows.clone(),
            Arc::new(|_| Ok(Secret::from_bytes([0; 32]))),
            Arc::new(|| Ok([0; 32])),
            Arc::new(|_| Launch::HISTORY),
        )
        .unwrap();
        let row = HostSession {
            id: id.to_string(),
            host: "test".into(),
            identity: None,
            user: "test".into(),
            address: "localhost".into(),
            port: 22,
            socket: None,
            folder: None,
            folder_confirmed: false,
            helper: None,
            note: HeldNote::default(),
            ending: true,
            automatic: false,
        };
        rows.save(&row).unwrap();
        shells.0.known.lock().unwrap().push(row);

        let holders = scripted(vec![
            ("hold-list", whole(&present)),
            ("hold-stop", String::new()),
            ("hold-list", whole(elsewhere)),
            ("hold-list", whole(saved)),
        ]);
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            end(Arc::downgrade(&shells.0), holders.clone(), id, None, None),
        )
        .await;
        assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/saved"));
        assert_eq!(shells.known()[0].folder.as_deref(), Some("/saved"));
        let folder = rows.load().unwrap()[0].folder.clone();

        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            end(
                Arc::downgrade(&shells.0),
                holders.clone(),
                id,
                None,
                folder.clone(),
            ),
        )
        .await;
        assert_eq!(rows.load().unwrap().len(), 1);
        assert_eq!(shells.known().len(), 1);

        end(Arc::downgrade(&shells.0), holders, id, None, folder).await;
        assert!(shells.known().is_empty());
        assert_eq!(rows.load().unwrap(), []);
    }

    /// A positive lookup identifies the folder of the session, also when the
    /// list is partial, and saves it for the next check and restart.
    #[tokio::test]
    async fn an_orphan_check_saves_its_folder_for_other_folders_and_restarts() {
        let id = HeldId::from_bytes([6; 16]);
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!(
            "{folder}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}"
        );
        for partial in [false, true] {
            let rows = Arc::new(Rows::default());
            let row = HostSession {
                folder: None,
                folder_confirmed: false,
                socket: None,
                ..ending_row(id, false)
            };
            let shells = shells_with(rows.clone(), &row);
            let discovery = if partial {
                format!("{present}\n{{\"more\":true}}")
            } else {
                present.clone()
            };
            let holders = scripted(vec![("hold-list", whole(&discovery))]);
            let dial = shells.dial(&holders, id, None, None);
            assert_eq!(
                dial.orphan().await.unwrap(),
                Some(4711),
                "partial: {partial}"
            );
            assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/saved"));
            assert_eq!(shells.known()[0].folder.as_deref(), Some("/saved"));

            let saved = rows.load().unwrap()[0].clone();
            let restarted = shells_with(rows.clone(), &saved);
            let elsewhere = r#"{"folder":"/elsewhere","missing":false,"lost_is_over":true}"#;
            let holders = scripted(vec![
                ("hold-list", whole(elsewhere)),
                ("hold-list", whole(elsewhere)),
            ]);
            let dial = restarted.dial(&holders, id, None, saved.folder.clone());
            for at in 0..2 {
                assert!(
                    dial.orphan().await.is_err(),
                    "partial: {partial}, empty /elsewhere {at}"
                );
            }
            let holders = scripted(vec![(
                "hold-list",
                whole(r#"{"folder":"/saved","missing":true,"lost_is_over":true}"#),
            )]);
            let dial = restarted.dial(&holders, id, None, saved.folder.clone());
            assert!(dial.orphan().await.is_err(), "partial: {partial}");
            let holders = scripted(vec![(
                "hold-list",
                whole(&format!("{folder}\n{{\"more\":true}}")),
            )]);
            let dial = restarted.dial(&holders, id, None, saved.folder.clone());
            assert!(dial.orphan().await.is_err(), "partial: {partial}");
            assert_eq!(rows.load().unwrap().len(), 1);
            assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/saved"));

            let holders = scripted(vec![("hold-list", whole(folder))]);
            let dial = restarted.dial(&holders, id, None, saved.folder);
            assert_eq!(dial.orphan().await.unwrap(), None, "partial: {partial}");
        }
    }

    #[tokio::test]
    async fn two_positive_orphan_checks_let_display_confirmation_clear_the_row() {
        let id = HeldId::from_bytes([7; 16]);
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!(
            "{folder}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}"
        );
        let rows = Arc::new(Rows::default());
        let shells = shells_with(rows.clone(), &ending_row(id, false));
        let holders = scripted(vec![
            ("hold-list", whole(&format!("{present}\n{{\"more\":true}}"))),
            ("hold-list", whole(&present)),
        ]);
        let dial = shells.dial(&holders, id, None, None);
        for _ in 0..2 {
            assert_eq!(dial.orphan().await.unwrap(), Some(4711));
        }
        assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/saved"));
        let holders = scripted(vec![
            ("hold-forget", whole("")),
            ("hold-list", whole(folder)),
        ]);
        let dial = shells.dial(&holders, id, None, rows.load().unwrap()[0].folder.clone());
        dial.clear_confirmed().await.unwrap();
        assert_eq!(rows.load().unwrap(), []);
        assert!(shells.known().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_close_saves_the_folder_its_partial_list_identified() {
        let id = HeldId::from_bytes([8; 16]);
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!(
            "{folder}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}\n{{\"more\":true}}"
        );
        let rows = Arc::new(Rows::default());
        let mut row = ending_row(id, true);
        row.folder = Some("/elsewhere".into());
        let shells = shells_with(rows.clone(), &row);
        let holders = scripted(vec![
            ("hold-list", whole(&present)),
            ("hold-stop", String::new()),
        ]);
        let weak = Arc::downgrade(&shells.0);
        let mut folder = Some("/elsewhere".to_owned());
        assert!(
            end_attempt(&weak, &holders, id, None, &mut folder)
                .await
                .is_err()
        );
        assert_eq!(folder.as_deref(), Some("/saved"));
        assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/saved"));
        assert_eq!(shells.known()[0].folder.as_deref(), Some("/saved"));
    }

    /// All leave the attempt after the session was seen in the folder, and
    /// its next list there no longer has it.
    #[tokio::test(start_paused = true)]
    async fn a_session_gone_after_an_unfinished_attempt_leaves_no_row() {
        let id = HeldId::from_bytes([27; 16]);
        let saved = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let older = r#"{"folder":"/saved","missing":false}"#;
        let seen = |place: &str, state| {
            whole(&format!(
                "{place}\n{{\"id\":\"{id}\",\"state\":\"{state}\"}}"
            ))
        };
        let given_up = vec![("hold-list", seen(saved, "waiting"))];
        let unanswered = vec![
            ("hold-list", seen(saved, "running")),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            ("hold-list", String::new()),
        ];
        // One that cannot tell is asked again before anything is forgotten.
        let unsure = vec![
            ("hold-list", seen(older, "running")),
            ("hold-stop", whole("")),
            ("hold-list", String::new()),
        ];
        for (what, mut replies) in [
            ("nothing ran in it yet", given_up),
            ("the last list failed", unanswered),
            ("the second look failed", unsure),
        ] {
            let rows = Arc::new(Rows::default());
            let shells = shells_with(rows.clone(), &ending_row(id, true));
            replies.push(("hold-list", whole(saved)));
            let ending = end(
                Arc::downgrade(&shells.0),
                scripted(replies),
                id,
                Some("/saved/one.sock".into()),
                None,
            );
            let over = tokio::time::timeout(Duration::from_secs(10), ending).await;
            assert!(over.is_ok(), "{what}");
            assert_eq!(rows.load().unwrap(), [], "{what}");
            assert!(shells.known().is_empty(), "{what}");
        }
    }

    #[tokio::test]
    async fn a_positive_final_list_saves_its_folder_before_coverage() {
        for partial in [false, true] {
            let id = HeldId::from_bytes([21; 16]);
            let saved = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
            let new = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
            let present_old = format!("{saved}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
            let present_new = format!(
                "{new}\n{{\"id\":\"{id}\",\"state\":\"running\"}}{}",
                if partial { "\n{\"more\":true}" } else { "" }
            );
            let rows = Arc::new(Rows::default());
            let shells = shells_with(rows.clone(), &ending_row(id, true));
            let holders = scripted(vec![
                ("hold-list", whole(&present_old)),
                ("hold-stop", whole("")),
                ("hold-forget", whole("")),
                ("hold-list", whole(&present_new)),
            ]);
            let weak = Arc::downgrade(&shells.0);
            let mut folder = None;
            assert!(
                end_attempt(&weak, &holders, id, None, &mut folder)
                    .await
                    .is_err()
            );
            assert_eq!(folder.as_deref(), Some("/new"), "partial: {partial}");
            assert_eq!(
                rows.load().unwrap()[0].folder.as_deref(),
                Some("/new"),
                "partial: {partial}"
            );
            assert_eq!(
                shells.known()[0].folder.as_deref(),
                Some("/new"),
                "partial: {partial}"
            );

            let row = rows.load().unwrap().remove(0);
            let restarted = shells_with(rows.clone(), &row);
            let holders = scripted(vec![("hold-list", whole(new))]);
            end(Arc::downgrade(&restarted.0), holders, id, None, row.folder).await;
            assert!(restarted.known().is_empty(), "partial: {partial}");
            assert_eq!(rows.load().unwrap(), Vec::<HostSession>::new());
        }
    }

    #[tokio::test]
    async fn an_empty_old_final_list_keeps_pending_until_new_confirms_absence() {
        let id = HeldId::from_bytes([23; 16]);
        let saved = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let new = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
        let present_new = format!("{new}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let rows = Arc::new(Rows::default());
        let shells = shells_with(rows.clone(), &ending_row(id, true));
        let holders = scripted(vec![
            ("hold-list", whole(&present_new)),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            ("hold-list", whole(saved)),
        ]);
        let mut folder = None;
        assert!(
            end_attempt(&Arc::downgrade(&shells.0), &holders, id, None, &mut folder,)
                .await
                .is_err()
        );
        assert_eq!(folder.as_deref(), Some("/new"));
        assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/new"));
        assert!(rows.load().unwrap()[0].ending);

        let row = rows.load().unwrap().remove(0);
        let restarted = shells_with(rows.clone(), &row);
        let holders = scripted(vec![("hold-list", whole(new))]);
        end(Arc::downgrade(&restarted.0), holders, id, None, row.folder).await;
        assert!(restarted.known().is_empty());
        assert_eq!(rows.load().unwrap(), Vec::<HostSession>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_final_folder_save_cannot_be_cleared_by_old_folder_after_restart() {
        for partial in [false, true] {
            for confirmed_seed in [false, true] {
                let id = HeldId::from_bytes([24; 16]);
                let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
                let new = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
                let present_old = format!("{old}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
                let present_new = format!(
                    "{new}\n{{\"id\":\"{id}\",\"state\":\"running\"}}{}",
                    if partial { "\n{\"more\":true}" } else { "" }
                );
                let rows = Arc::new(Rows::default());
                let store = Arc::new(FlakyNewFolderRows {
                    inner: rows.clone(),
                    fail: std::sync::atomic::AtomicBool::new(true),
                });
                let mut row = ending_row(id, true);
                row.folder = Some("/old".into());
                row.folder_confirmed = confirmed_seed;
                let shells = shells_with(store.clone(), &row);
                assert_eq!(rows.load().unwrap(), vec![row.clone()]);
                let holders = scripted(vec![
                    ("hold-list", whole(&present_old)),
                    ("hold-stop", whole("")),
                    ("hold-forget", whole("")),
                    ("hold-list", whole(&present_new)),
                ]);
                let mut folder = row.folder.clone();
                assert!(
                    end_attempt(&Arc::downgrade(&shells.0), &holders, id, None, &mut folder,)
                        .await
                        .is_err()
                );
                assert_eq!(folder.as_deref(), Some("/new"), "partial: {partial}");
                let persisted = rows.load().unwrap().remove(0);
                let mut expected = row;
                expected.folder_confirmed = false;
                assert_eq!(
                    persisted, expected,
                    "partial: {partial}, seed: {confirmed_seed}"
                );
                drop(shells);
                let fresh_rows = Arc::new(Rows::default());
                let restarted = shells_with(fresh_rows.clone(), &persisted);
                let holders = scripted(vec![("hold-list", whole(old))]);
                let _ = tokio::time::timeout(
                    Duration::from_millis(1),
                    end(
                        Arc::downgrade(&restarted.0),
                        holders,
                        id,
                        persisted.socket.clone(),
                        persisted.folder.clone(),
                    ),
                )
                .await;
                assert_eq!(
                    fresh_rows.load().unwrap(),
                    vec![persisted],
                    "partial: {partial}, seed: {confirmed_seed}"
                );
                assert_eq!(
                    restarted.known().len(),
                    1,
                    "partial: {partial}, seed: {confirmed_seed}"
                );
                assert!(
                    restarted.known()[0].ending,
                    "partial: {partial}, seed: {confirmed_seed}"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_save_from_the_start_cannot_be_cleared_by_old_folder_after_restart() {
        let id = HeldId::from_bytes([26; 16]);
        let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let new = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
        let present_old = format!(
            "{old}
{{\"id\":\"{id}\",\"state\":\"running\"}}"
        );
        let present_new = format!(
            "{new}
{{\"id\":\"{id}\",\"state\":\"running\"}}"
        );
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        let shells = shells_with(store.clone(), &row);
        store.fail.store(true, Ordering::SeqCst);
        let holders = scripted(vec![
            ("hold-list", whole(&present_old)),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            ("hold-list", whole(&present_new)),
        ]);
        let mut folder = row.folder.clone();
        assert!(
            end_attempt(&Arc::downgrade(&shells.0), &holders, id, None, &mut folder,)
                .await
                .is_err()
        );
        assert_eq!(rows.load().unwrap(), vec![row.clone()]);
        drop(shells);
        let fresh_rows = Arc::new(Rows::default());
        let restarted = shells_with(fresh_rows.clone(), &row);
        let holders = scripted(vec![("hold-list", whole(old))]);
        let _ = tokio::time::timeout(
            Duration::from_millis(1),
            end(
                Arc::downgrade(&restarted.0),
                holders,
                id,
                None,
                row.folder.clone(),
            ),
        )
        .await;
        assert_eq!(fresh_rows.load().unwrap(), vec![row]);
        assert_eq!(restarted.known().len(), 1);
    }

    /// The first list already shows the session in another folder, and that
    /// does not reach the disk.
    #[tokio::test(start_paused = true)]
    async fn a_failed_first_folder_save_cannot_be_cleared_by_old_folder_after_restart() {
        for partial in [false, true] {
            let id = HeldId::from_bytes([28; 16]);
            let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
            let new = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
            let present_new = format!(
                "{new}\n{{\"id\":\"{id}\",\"state\":\"running\"}}{}",
                if partial { "\n{\"more\":true}" } else { "" }
            );
            let rows = Arc::new(Rows::default());
            let store = Arc::new(FlakyNewFolderRows {
                inner: rows.clone(),
                fail: std::sync::atomic::AtomicBool::new(true),
            });
            let mut row = ending_row(id, true);
            row.folder = Some("/old".into());
            row.folder_confirmed = true;
            let shells = shells_with(store, &row);
            // No stop is scripted: nothing may reach the host before the save.
            let holders = scripted(vec![("hold-list", whole(&present_new))]);
            let mut folder = row.folder.clone();
            assert!(
                end_attempt(&Arc::downgrade(&shells.0), &holders, id, None, &mut folder)
                    .await
                    .is_err()
            );
            assert_eq!(folder.as_deref(), Some("/new"), "partial: {partial}");
            let persisted = rows.load().unwrap().remove(0);
            row.folder_confirmed = false;
            assert_eq!(persisted, row, "partial: {partial}");
            drop(shells);

            let fresh_rows = Arc::new(Rows::default());
            let restarted = shells_with(fresh_rows.clone(), &persisted);
            let weak = Arc::downgrade(&restarted.0);
            let mut folder = persisted.folder.clone();
            let holders = scripted(vec![("hold-list", whole(old))]);
            assert!(
                end_attempt(&weak, &holders, id, None, &mut folder)
                    .await
                    .is_err(),
                "partial: {partial}"
            );
            assert_eq!(fresh_rows.load().unwrap(), vec![persisted.clone()]);
            assert_eq!(restarted.known().clone(), vec![persisted]);

            // The retry finds it in the new folder, and ends once it is gone
            // from there.
            let holders = scripted(vec![
                ("hold-list", whole(&present_new)),
                ("hold-stop", whole("")),
                ("hold-forget", whole("")),
                ("hold-list", whole(new)),
            ]);
            end(weak, holders, id, None, folder).await;
            assert!(restarted.known().is_empty(), "partial: {partial}");
            assert_eq!(fresh_rows.load().unwrap(), [], "partial: {partial}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_gone_from_a_folder_whose_save_failed_leaves_no_row() {
        let id = HeldId::from_bytes([29; 16]);
        let new = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
        let present_new = format!("{new}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyNewFolderRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(true),
        });
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(store.clone(), &row);
        let weak = Arc::downgrade(&shells.0);
        let mut folder = row.folder.clone();
        let holders = scripted(vec![("hold-list", whole(&present_new))]);
        assert!(
            end_attempt(&weak, &holders, id, None, &mut folder)
                .await
                .is_err()
        );
        store.fail.store(false, Ordering::SeqCst);
        assert_eq!(folder.as_deref(), Some("/new"));
        let holders = scripted(vec![("hold-list", whole(new))]);
        let ending = end(weak, holders, id, None, folder);
        let over = tokio::time::timeout(Duration::from_secs(1), ending).await;
        assert!(over.is_ok());
        assert!(shells.known().is_empty());
        assert_eq!(rows.load().unwrap(), []);
    }

    /// Neither says where the session is, so what was known of it stays.
    #[tokio::test]
    async fn a_list_that_tells_nothing_keeps_the_confirmed_folder() {
        let id = HeldId::from_bytes([30; 16]);
        let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let partial = whole(&format!("{old}\n{{\"more\":true}}"));
        for told in [
            vec![("hold-list", String::new())],
            vec![(
                "hold-list",
                whole(r#"{"folder":"/elsewhere","missing":false}"#),
            )],
            vec![("hold-list", whole(r#"{"folder":"/old","missing":true}"#))],
            vec![("hold-list", partial.clone()), ("hold-stop", String::new())],
            vec![
                ("hold-list", partial),
                ("hold-stop", whole("")),
                ("hold-forget", whole("")),
                (
                    "hold-list",
                    whole(r#"{"folder":"/elsewhere","missing":false}"#),
                ),
            ],
            // An older helper names no folder.
            vec![
                (
                    "hold-list",
                    whole(&format!(
                        r#"{{"id":"{id}","state":"ended","record":{{"exit":{{"code":0}}}}}}"#
                    )),
                ),
                ("hold-forget", whole("")),
                ("hold-list", whole("")),
            ],
        ] {
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, true);
            row.folder = Some("/old".into());
            row.folder_confirmed = true;
            let shells = shells_with(rows.clone(), &row);
            let weak = Arc::downgrade(&shells.0);
            let mut folder = row.folder.clone();
            let holders = scripted(told.clone());
            assert!(
                end_attempt(&weak, &holders, id, None, &mut folder)
                    .await
                    .is_err(),
                "{told:?}"
            );
            assert_eq!(rows.load().unwrap(), vec![row], "{told:?}");

            let holders = scripted(vec![("hold-list", whole(old))]);
            end(weak, holders, id, None, folder).await;
            assert!(shells.known().is_empty(), "{told:?}");
            assert_eq!(rows.load().unwrap(), [], "{told:?}");
        }
    }

    /// A partial list leaves it out, and it is seen elsewhere only after the
    /// stop.
    #[tokio::test]
    async fn a_failed_final_save_after_a_partial_list_takes_back_the_old_folder() {
        let id = HeldId::from_bytes([31; 16]);
        let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let new = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyNewFolderRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(true),
        });
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(store, &row);
        let holders = scripted(vec![
            ("hold-list", whole(&format!("{old}\n{{\"more\":true}}"))),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            (
                "hold-list",
                whole(&format!("{new}\n{{\"id\":\"{id}\",\"state\":\"running\"}}")),
            ),
        ]);
        let mut folder = row.folder.clone();
        assert!(
            end_attempt(&Arc::downgrade(&shells.0), &holders, id, None, &mut folder)
                .await
                .is_err()
        );
        let persisted = rows.load().unwrap().remove(0);
        row.folder_confirmed = false;
        assert_eq!(persisted, row);
        drop(shells);

        let restarted = shells_with(rows.clone(), &persisted);
        let holders = scripted(vec![("hold-list", whole(old))]);
        let mut folder = persisted.folder.clone();
        assert!(
            end_attempt(
                &Arc::downgrade(&restarted.0),
                &holders,
                id,
                None,
                &mut folder
            )
            .await
            .is_err()
        );
        assert_eq!(rows.load().unwrap(), vec![persisted]);
    }

    /// The row learned `/new` after this close began in `/old`.
    #[tokio::test]
    async fn a_failed_save_takes_back_the_folder_the_row_has() {
        let id = HeldId::from_bytes([32; 16]);
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let mut row = ending_row(id, true);
        row.folder = Some("/new".into());
        row.folder_confirmed = true;
        let shells = shells_with(store, &row);
        let weak = Arc::downgrade(&shells.0);
        let mut folder = Some("/old".to_owned());
        // It proves nothing about the row's folder, which stays confirmed.
        let holders = scripted(vec![(
            "hold-list",
            whole(r#"{"folder":"/old","missing":false}"#),
        )]);
        assert!(
            end_attempt(&weak, &holders, id, None, &mut folder)
                .await
                .is_err()
        );
        assert_eq!(rows.load().unwrap(), vec![row.clone()]);

        assert_eq!(
            shells.suspend_folder(id).await.unwrap().as_deref(),
            Some("/new")
        );
        assert!(!rows.load().unwrap()[0].folder_confirmed);
        shells.restore_folder(id, "/old".into()).await;
        assert!(!rows.load().unwrap()[0].folder_confirmed);
        shells.restore_folder(id, "/new".into()).await;
        assert_eq!(rows.load().unwrap(), vec![row]);
    }

    /// The deadline of a host's removal drops an attempt anywhere.
    #[tokio::test]
    async fn a_dropped_attempt_still_rolls_back_a_failed_suspension() {
        let id = HeldId::from_bytes([33; 16]);
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(store.clone(), &row);
        store.fail.store(true, Ordering::SeqCst);
        {
            let mut suspending = Box::pin(shells.suspend_folder(id));
            std::future::poll_fn(|cx| {
                assert!(Future::poll(suspending.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
        }
        let _writer_is_done = shells.writing(&row.id).lock_owned().await;
        assert!(shells.folder_confirmed(id, Some("/old")));
        assert_eq!(rows.load().unwrap(), vec![row]);
    }

    #[tokio::test]
    async fn a_host_that_is_away_costs_a_pending_close_no_write() {
        struct Away;
        impl HostWay for Away {
            fn link(&self) -> BoxFuture<'_, Result<Arc<dyn SshConnection>, String>> {
                Box::pin(async { Err("the host is away".into()) })
            }
            fn helper(&self) -> BoxFuture<'_, Result<Reached, String>> {
                Box::pin(async { Err("the host is away".into()) })
            }
            fn nonce(&self) -> io::Result<Nonce> {
                Err(io::Error::other("unused nonce"))
            }
        }
        let id = HeldId::from_bytes([34; 16]);
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(store.clone(), &row);
        // Any write would fail first, and say so.
        store.fail.store(true, Ordering::SeqCst);
        let mut folder = row.folder.clone();
        let why = end_attempt(
            &Arc::downgrade(&shells.0),
            &HostHolders::new(Arc::new(Away)),
            id,
            None,
            &mut folder,
        )
        .await
        .unwrap_err();
        assert_eq!(why, "the host is away");
        assert_eq!(rows.load().unwrap(), vec![row]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_folder_write_before_remote_effects_dispatches_nothing() {
        let id = HeldId::from_bytes([25; 16]);
        let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let present_old = format!("{old}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(store.clone(), &row);
        assert_eq!(rows.load().unwrap(), vec![row.clone()]);
        store.fail.store(true, Ordering::SeqCst);
        // No stop or forget answers are scripted: dispatching either fails.
        let holders = scripted(vec![("hold-list", whole(&present_old))]);
        let mut folder = row.folder.clone();
        assert!(
            end_attempt(&Arc::downgrade(&shells.0), &holders, id, None, &mut folder,)
                .await
                .is_err()
        );
        assert_eq!(folder.as_deref(), Some("/old"));
        assert_eq!(rows.load().unwrap(), vec![row]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_save_of_a_positive_final_folder_keeps_the_row_pending() {
        let id = HeldId::from_bytes([22; 16]);
        let saved = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let new = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
        let present_old = format!("{saved}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let present_new = format!("{new}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyNewFolderRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(true),
        });
        let row = ending_row(id, true);
        rows.save(&row).unwrap();
        let shells = HostShells::new(
            Arc::new(NoLinks),
            store.clone(),
            Arc::new(|_| Ok(Secret::from_bytes([0; 32]))),
            Arc::new(|| Ok([0; 32])),
            Arc::new(|_| Launch::HISTORY),
        )
        .unwrap();
        shells.known().push(row);
        let holders = scripted(vec![
            ("hold-list", whole(&present_old)),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            ("hold-list", whole(&present_new)),
        ]);
        let weak = Arc::downgrade(&shells.0);
        let mut folder = None;
        assert!(
            end_attempt(&weak, &holders, id, None, &mut folder)
                .await
                .is_err()
        );
        assert_eq!(folder.as_deref(), Some("/new"));
        let persisted = rows.load().unwrap().remove(0);
        assert_eq!(persisted.folder.as_deref(), Some("/saved"));
        assert!(!persisted.folder_confirmed);
        store.fail.store(false, Ordering::SeqCst);
        drop(shells);
        let fresh_rows = Arc::new(Rows::default());
        let restarted = shells_with(fresh_rows.clone(), &persisted);
        let holders = scripted(vec![("hold-list", whole(saved))]);
        let _ = tokio::time::timeout(
            Duration::from_millis(1),
            end(
                Arc::downgrade(&restarted.0),
                holders,
                id,
                None,
                persisted.folder.clone(),
            ),
        )
        .await;
        assert_eq!(fresh_rows.load().unwrap(), vec![persisted.clone()]);
        assert_eq!(restarted.known().len(), 1);
        assert!(restarted.known()[0].ending);
        let holders = scripted(vec![
            ("hold-list", whole(&present_new)),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            ("hold-list", whole(new)),
        ]);
        let mut folder = persisted.folder.clone();
        end_attempt(
            &Arc::downgrade(&restarted.0),
            &holders,
            id,
            None,
            &mut folder,
        )
        .await
        .unwrap();
        assert_eq!(
            fresh_rows.load().unwrap()[0].folder.as_deref(),
            Some("/new")
        );
    }

    struct FlakyRows {
        inner: Arc<Rows>,
        fail: std::sync::atomic::AtomicBool,
    }

    impl HostSessionStore for FlakyRows {
        fn load(&self) -> io::Result<Vec<HostSession>> {
            self.inner.load()
        }
        fn save(&self, row: &HostSession) -> io::Result<()> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(io::Error::other("disk full"));
            }
            self.inner.save(row)
        }
        fn remove(&self, id: &str) -> io::Result<()> {
            self.inner.remove(id)
        }
        fn helped(&self) -> Vec<String> {
            self.inner.helped()
        }
        fn set_helped(&self, hosts: &[String]) -> io::Result<()> {
            self.inner.set_helped(hosts)
        }
    }

    struct FlakyNewFolderRows {
        inner: Arc<Rows>,
        fail: std::sync::atomic::AtomicBool,
    }

    impl HostSessionStore for FlakyNewFolderRows {
        fn load(&self) -> io::Result<Vec<HostSession>> {
            self.inner.load()
        }
        fn save(&self, row: &HostSession) -> io::Result<()> {
            if self.fail.load(Ordering::SeqCst) && row.folder.as_deref() == Some("/new") {
                return Err(io::Error::other("disk full"));
            }
            self.inner.save(row)
        }
        fn remove(&self, id: &str) -> io::Result<()> {
            self.inner.remove(id)
        }
        fn helped(&self) -> Vec<String> {
            self.inner.helped()
        }
        fn set_helped(&self, hosts: &[String]) -> io::Result<()> {
            self.inner.set_helped(hosts)
        }
    }

    /// Discovery may update memory while its durable write fails. A fresh
    /// registry must not accept the old folder as proof that the program ended.
    async fn unsaved_live_folder_after_restart(via_dial: bool) {
        let id = HeldId::from_bytes([61; 16]);
        let mut protected = Vec::new();
        for partial in [false, true] {
            for socket in [None, Some("/old/session.sock".to_owned())] {
                for has_folder in [false, true] {
                    let rows = Arc::new(Rows::default());
                    let store = Arc::new(FlakyNewFolderRows {
                        inner: rows.clone(),
                        fail: std::sync::atomic::AtomicBool::new(false),
                    });
                    let mut row = ending_row(id, false);
                    row.folder = has_folder.then(|| "/old".to_owned());
                    row.folder_confirmed = has_folder;
                    row.socket.clone_from(&socket);
                    let shells = shells_with(store.clone(), &row);
                    store.fail.store(true, Ordering::SeqCst);
                    let present = format!(
                        "{{\"folder\":\"/new\",\"missing\":false,\"lost_is_over\":true}}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}{}",
                        if partial { "\n{\"more\":true}" } else { "" }
                    );
                    let holders = scripted(vec![("hold-list", whole(&present))]);
                    let dial = shells.dial(&holders, id, socket.clone(), row.folder.clone());
                    if via_dial {
                        assert!(matches!(dial.dial().await, Err(DialError::Gone)));
                    } else {
                        assert_eq!(dial.orphan().await.unwrap(), Some(4711));
                    }
                    assert_eq!(shells.known()[0].folder.as_deref(), Some("/new"));
                    let saved = rows.load().unwrap()[0].clone();
                    // The folder of the socket is written down when it is withdrawn.
                    let known = row.folder.or_else(|| folder_of_socket(socket.as_deref()));
                    assert_eq!(saved.folder, known);
                    assert!(!saved.folder_confirmed);
                    drop((dial, shells));
                    let restarted = shells_with(rows.clone(), &saved);
                    let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
                    let holders = scripted(vec![("hold-list", whole(old))]);
                    let dial = restarted.dial(&holders, id, saved.socket, saved.folder);
                    let result = dial.orphan().await;
                    protected.push((partial, socket.is_some(), has_folder, result.is_err()));
                    assert_eq!(rows.load().unwrap().len(), 1);
                }
            }
        }
        assert!(
            protected.iter().all(|(_, _, _, kept)| *kept),
            "{protected:?}"
        );
    }

    /// An older app knew a session by its socket alone. The folder of that is
    /// what a list elsewhere puts out of date.
    #[tokio::test(start_paused = true)]
    async fn a_close_known_by_its_socket_survives_an_unsaved_folder_and_a_restart() {
        let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        for partial in [false, true] {
            let id = HeldId::from_bytes([74; 16]);
            let rows = Arc::new(Rows::default());
            let store = Arc::new(FlakyNewFolderRows {
                inner: rows.clone(),
                fail: std::sync::atomic::AtomicBool::new(true),
            });
            let mut row = ending_row(id, true);
            row.socket = Some("/old/one.sock".into());
            let shells = shells_with(store, &row);
            let present = format!(
                "{{\"folder\":\"/new\",\"missing\":false,\"lost_is_over\":true}}\n{{\"id\":\"{id}\",\"state\":\"running\"}}{}",
                if partial { "\n{\"more\":true}" } else { "" }
            );
            let holders = scripted(vec![("hold-list", whole(&present))]);
            let (weak, mut folder) = (Arc::downgrade(&shells.0), Some("/old".to_owned()));
            let tried = end_attempt(&weak, &holders, id, row.socket.as_deref(), &mut folder);
            assert!(tried.await.is_err());
            drop(shells);

            let saved = rows.load().unwrap().remove(0);
            let restarted = shells_with(rows.clone(), &saved);
            let holders = scripted(vec![("hold-list", whole(old))]);
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                end(
                    Arc::downgrade(&restarted.0),
                    holders,
                    id,
                    saved.socket,
                    saved.folder,
                ),
            )
            .await;
            assert_eq!(rows.load().unwrap().len(), 1, "partial: {partial}");
        }
    }

    /// Nothing on disk says where it was, so an empty folder proves nothing.
    #[tokio::test(start_paused = true)]
    async fn a_close_without_a_known_folder_survives_an_unsaved_folder_and_a_restart() {
        let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        for partial in [false, true] {
            let id = HeldId::from_bytes([77; 16]);
            let rows = Arc::new(Rows::default());
            let store = Arc::new(FlakyNewFolderRows {
                inner: rows.clone(),
                fail: std::sync::atomic::AtomicBool::new(true),
            });
            let shells = shells_with(store, &ending_row(id, true));
            let present = format!(
                "{{\"folder\":\"/new\",\"missing\":false,\"lost_is_over\":true}}\n{{\"id\":\"{id}\",\"state\":\"running\"}}{}",
                if partial { "\n{\"more\":true}" } else { "" }
            );
            let holders = scripted(vec![("hold-list", whole(&present))]);
            let mut folder = None;
            let weak = Arc::downgrade(&shells.0);
            let tried = end_attempt(&weak, &holders, id, None, &mut folder);
            assert!(tried.await.is_err());
            drop(shells);

            let saved = rows.load().unwrap().remove(0);
            let restarted = shells_with(rows.clone(), &saved);
            let holders = scripted(vec![("hold-list", whole(old))]);
            let mut folder = saved.folder;
            let weak = Arc::downgrade(&restarted.0);
            let tried = end_attempt(&weak, &holders, id, None, &mut folder);
            assert!(tried.await.is_err(), "partial: {partial}");
            assert_eq!(rows.load().unwrap().len(), 1, "partial: {partial}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_close_without_any_known_folder_asks_until_its_session_is_found() {
        let id = HeldId::from_bytes([87; 16]);
        let rows = Arc::new(Rows::default());
        let shells = shells_with(rows.clone(), &ending_row(id, true));
        let empty = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let new = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
        let found = format!("{new}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        // Asked at 0, 2, 6, 14, 30, 62 and then every 60 seconds.
        let mut replies = vec![("hold-list", whole(empty)); 8];
        replies.extend([
            ("hold-list", whole(&found)),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            ("hold-list", whole(new)),
        ]);
        let weak = Arc::downgrade(&shells.0);
        let ending = tokio::spawn(end(weak, scripted(replies), id, None, None));
        tokio::time::sleep(Duration::from_secs(200)).await;
        assert!(rows.load().unwrap()[0].ending, "a warning would stay");
        tokio::time::timeout(Duration::from_secs(60), ending)
            .await
            .expect("it is found and ended")
            .unwrap();
        assert_eq!(rows.load().unwrap(), []);
    }

    /// Its warning could not be dismissed, and any folder would count.
    #[tokio::test(start_paused = true)]
    async fn a_dial_without_any_known_folder_never_counts_absences() {
        let id = HeldId::from_bytes([88; 16]);
        let rows = Arc::new(Rows::default());
        let row = ending_row(id, false);
        let shells = shells_with(rows.clone(), &row);
        let empty = |folder| {
            let line = format!("{{\"folder\":\"{folder}\",\"missing\":false}}");
            ("hold-list", whole(&line))
        };
        let holders = scripted(
            ["/old", "/other"]
                .repeat(3)
                .into_iter()
                .map(empty)
                .collect(),
        );
        let dial = shells.dial(&holders, id, None, None);
        for _ in 0..6 {
            assert!(matches!(dial.dial().await, Err(DialError::Io(_))));
            tokio::time::advance(Duration::from_secs(30)).await;
        }
        assert_eq!(rows.load().unwrap(), [row]);
    }

    /// The greeting of a reconnect gives up before a silent list does.
    #[tokio::test(start_paused = true)]
    async fn a_dial_given_up_during_its_list_starts_the_minute_again() {
        let id = HeldId::from_bytes([89; 16]);
        let mut row = ending_row(id, false);
        row.folder = Some("/old".into());
        let shells = shells_with(Arc::new(Rows::default()), &row);
        let empty = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let host = Arc::new(ScriptedHost::new(vec![("hold-list", whole(empty)); 7]));
        let holders = HostHolders::new(Arc::new(Open {
            connection: host.clone(),
            helper: "/guard".into(),
            nonce: Arc::new(|| Ok([0; 32])),
        }));
        let dial = shells.dial(&holders, id, None, row.folder);
        for _ in 0..3 {
            assert!(matches!(dial.dial().await, Err(DialError::Io(_))));
            tokio::time::sleep(Duration::from_secs(19)).await;
        }
        *host.stall.lock().unwrap() = Some("hold-list");
        let given_up = tokio::time::timeout(Duration::from_secs(10), dial.dial()).await;
        assert!(given_up.is_err());
        for _ in 0..2 {
            assert!(matches!(dial.dial().await, Err(DialError::Io(_))));
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        assert!(matches!(dial.dial().await, Err(DialError::Gone)));
    }

    /// Another lookup may find the session while a close waits for its turn.
    #[tokio::test(start_paused = true)]
    async fn a_close_that_waited_asks_about_the_folder_found_meanwhile() {
        for known in [None, Some("/old".to_owned())] {
            let id = HeldId::from_bytes([78; 16]);
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, true);
            row.folder_confirmed = known.is_some();
            row.folder.clone_from(&known);
            let shells = shells_with(rows.clone(), &row);
            let turn = shells.lookup(id).lock_owned().await;
            let empty = |folder| {
                whole(&format!(
                    "{{\"folder\":\"{folder}\",\"missing\":false,\"lost_is_over\":true}}"
                ))
            };
            let host = Arc::new(ScriptedHost::new(vec![
                ("hold-list", empty("/old")),
                ("hold-list", empty("/new")),
            ]));
            let holders = HostHolders::new(Arc::new(Open {
                connection: host.clone(),
                helper: "/guard".into(),
                nonce: Arc::new(|| Ok([0; 32])),
            }));
            let ending = tokio::spawn(end(
                Arc::downgrade(&shells.0),
                holders,
                id,
                None,
                known.clone(),
            ));
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(shells.remember_folder(id, "/new".into()).await);
            drop(turn);
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(host.replies.lock().unwrap().len(), 1, "known: {known:?}");
            assert_eq!(rows.load().unwrap().len(), 1, "known: {known:?}");
            tokio::time::timeout(Duration::from_secs(10), ending)
                .await
                .expect("an empty /new ends it")
                .unwrap();
            assert_eq!(rows.load().unwrap(), [], "known: {known:?}");
        }
    }

    #[tokio::test]
    async fn a_removed_session_leaves_no_mark_of_an_unsaved_folder() {
        let id = HeldId::from_bytes([79; 16]);
        let store = Arc::new(FlakyRows {
            inner: Arc::new(Rows::default()),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let shells = shells_with(store.clone(), &ending_row(id, false));
        store.fail.store(true, Ordering::SeqCst);
        assert!(shells.note_socket(id, "/old/one.sock").await);
        assert!(unsaved_has(&shells, id));
        store.fail.store(false, Ordering::SeqCst);
        shells.remove(id).await.unwrap();
        assert!(!unsaved_has(&shells, id));
    }

    #[tokio::test]
    async fn a_folder_that_cannot_be_withdrawn_keeps_the_row_and_the_host_is_not_asked() {
        for folder in [None, Some("/old".to_owned())] {
            let id = HeldId::from_bytes([76; 16]);
            let rows = Arc::new(Rows::default());
            let store = Arc::new(FlakyRows {
                inner: rows.clone(),
                fail: std::sync::atomic::AtomicBool::new(false),
            });
            let mut row = ending_row(id, true);
            row.socket = Some("/old/one.sock".into());
            row.folder_confirmed = folder.is_some();
            row.folder = folder;
            let shells = shells_with(store.clone(), &row);
            store.fail.store(true, Ordering::SeqCst);
            // Any command would panic here.
            let holders = scripted(vec![]);
            let (weak, mut known) = (Arc::downgrade(&shells.0), Some("/old".to_owned()));
            let tried = end_attempt(&weak, &holders, id, row.socket.as_deref(), &mut known);
            assert!(tried.await.is_err());
            assert_eq!(*shells.known(), vec![row.clone()]);
            assert_eq!(rows.load().unwrap(), vec![row]);
        }
    }

    #[tokio::test]
    async fn a_session_known_by_its_socket_is_over_when_its_folder_is_empty() {
        let old = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        for ending in [false, true] {
            let id = HeldId::from_bytes([75; 16]);
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, ending);
            row.socket = Some("/old/one.sock".into());
            let shells = shells_with(rows.clone(), &row);
            let holders = scripted(vec![("hold-list", whole(old))]);
            if ending {
                let (weak, mut folder) = (Arc::downgrade(&shells.0), Some("/old".to_owned()));
                let tried = end_attempt(&weak, &holders, id, row.socket.as_deref(), &mut folder);
                assert_eq!(tried.await, Ok(()));
            } else {
                let dial = shells.dial(&holders, id, row.socket, None);
                assert_eq!(dial.orphan().await, Ok(None));
            }
        }
    }

    #[tokio::test]
    async fn an_unsaved_live_dial_folder_cannot_be_cleared_by_the_old_folder_after_restart() {
        unsaved_live_folder_after_restart(true).await;
    }

    #[tokio::test]
    async fn an_unsaved_live_orphan_folder_cannot_be_cleared_by_the_old_folder_after_restart() {
        unsaved_live_folder_after_restart(false).await;
    }

    #[tokio::test]
    async fn an_unchanged_live_folder_still_proves_that_its_session_ended() {
        let id = HeldId::from_bytes([62; 16]);
        for socket in [None, Some("/old/session.sock".to_owned())] {
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, false);
            row.folder = Some("/old".into());
            row.folder_confirmed = true;
            row.socket.clone_from(&socket);
            let shells = shells_with(rows.clone(), &row);
            let holders = scripted(vec![(
                "hold-list",
                whole(r#"{"folder":"/old","missing":false,"lost_is_over":true}"#),
            )]);
            let dial = shells.dial(&holders, id, socket, row.folder.clone());
            assert_eq!(dial.orphan().await.unwrap(), None);
            assert!(rows.load().unwrap()[0].folder_confirmed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_live_discovered_folder_is_saved_again_without_another_lookup() {
        let id = HeldId::from_bytes([63; 16]);
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyNewFolderRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let mut row = ending_row(id, false);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(store.clone(), &row);
        store.fail.store(true, Ordering::SeqCst);
        let present = format!(
            "{{\"folder\":\"/new\",\"missing\":false}}\n{{\"id\":\"{id}\",\"state\":\"running\"}}"
        );
        // No reply is provided for a second lookup: only persistence is retried.
        let holders = scripted(vec![
            ("hold-list", whole(&present)),
            ("hold-connect", String::new()),
        ]);
        let dial = shells.dial(&holders, id, None, row.folder);
        let _connected = dial.dial().await.expect("the live session connects");
        assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/old"));
        store.fail.store(false, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if rows.load().unwrap()[0].folder.as_deref() == Some("/new") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(rows.load().unwrap()[0].folder_confirmed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_live_retry_cannot_confirm_an_observation_during_a_new_lookup() {
        let id = HeldId::from_bytes([64; 16]);
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyNewFolderRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let mut row = ending_row(id, false);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(store.clone(), &row);
        store.fail.store(true, Ordering::SeqCst);
        let gate = Arc::new(tokio::sync::Notify::new());
        let asked = Arc::new(tokio::sync::Notify::new());
        let present = format!(
            "{{\"folder\":\"/new\",\"missing\":false}}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}"
        );
        let host = Arc::new(ScriptedHost::gated(
            vec![("hold-list", whole(&present))],
            gate.clone(),
            asked.clone(),
        ));
        let holders = HostHolders::new(Arc::new(Open {
            connection: host,
            helper: "/guard".into(),
            nonce: Arc::new(|| Ok([0; 32])),
        }));
        let dial = shells.dial(&holders, id, None, row.folder.clone());
        // A retry retained the previous observation before discovery was asked again.
        *dial.dial.identified.lock().unwrap() = Some("/old".into());
        dial.retry_folder();
        let checking = {
            let dial = dial.clone();
            tokio::spawn(async move { dial.orphan().await })
        };
        asked.notified().await;
        tokio::time::advance(SOONEST * 2).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        gate.notify_one();
        assert_eq!(checking.await.unwrap().unwrap(), Some(4711));
        let saved = rows.load().unwrap()[0].clone();
        drop((dial, shells));
        let restarted = shells_with(rows.clone(), &saved);
        let holders = scripted(vec![(
            "hold-list",
            whole(r#"{"folder":"/old","missing":false}"#),
        )]);
        let dial = restarted.dial(&holders, id, saved.socket, saved.folder);
        assert!(
            dial.orphan().await.is_err(),
            "a stale retry authorized the old folder"
        );
    }

    #[tokio::test]
    async fn a_helper_issued_socket_proves_absence_before_and_after_restart() {
        let id = HeldId::from_bytes([65; 16]);
        let rows = Arc::new(Rows::default());
        let row = HostSession {
            folder: None,
            folder_confirmed: false,
            socket: None,
            ..ending_row(id, false)
        };
        let shells = shells_with(rows.clone(), &row);
        assert!(shells.note_socket(id, "/old/session.sock").await);
        let mut results = Vec::new();
        for restarted in [false, true] {
            let saved = rows.load().unwrap()[0].clone();
            let current = if restarted {
                shells_with(rows.clone(), &saved)
            } else {
                shells.clone()
            };
            let holders = scripted(vec![(
                "hold-list",
                whole(r#"{"folder":"/old","missing":false}"#),
            )]);
            let dial = current.dial(&holders, id, saved.socket, saved.folder);
            results.push(dial.orphan().await == Ok(None));
        }
        assert_eq!(results, vec![true, true]);
    }

    #[tokio::test]
    async fn a_direct_live_socket_still_connects_when_storage_is_full() {
        let id = HeldId::from_bytes([66; 16]);
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyRows {
            inner: rows,
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let row = HostSession {
            folder: Some("/old".into()),
            folder_confirmed: true,
            socket: Some("/old/session.sock".into()),
            ..ending_row(id, false)
        };
        let shells = shells_with(store.clone(), &row);
        store.fail.store(true, Ordering::SeqCst);
        let mut host = ScriptedHost::new(vec![]);
        host.reachable = true;
        let holders = HostHolders::new(Arc::new(Open {
            connection: Arc::new(host),
            helper: "/guard".into(),
            nonce: Arc::new(|| Ok([0; 32])),
        }));
        let dial = shells.dial(&holders, id, row.socket, row.folder);
        assert!(
            dial.dial().await.is_ok(),
            "a direct connection needs no folder write"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn closing_a_session_that_is_absent_from_its_own_folder_ends_its_record() {
        for socket in [None, Some("/old/session.sock".to_owned())] {
            let id = HeldId::from_bytes([68; 16]);
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, false);
            row.folder = Some("/old".into());
            row.folder_confirmed = true;
            row.socket.clone_from(&socket);
            let shells = shells_with(rows.clone(), &row);
            assert!(shells.mark_ending(id, false).await);
            let holders = scripted(vec![(
                "hold-list",
                whole(r#"{"folder":"/old","missing":false,"lost_is_over":true}"#),
            )]);
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                end(
                    Arc::downgrade(&shells.0),
                    holders,
                    id,
                    socket.clone(),
                    row.folder,
                ),
            )
            .await;
            assert_eq!(rows.load().unwrap(), [], "socket: {socket:?}");
        }
    }

    /// Two attempts may run at once, as when its host is removed right after.
    #[tokio::test]
    async fn an_attempt_after_the_one_that_ended_a_session_has_nothing_left_to_do() {
        let id = HeldId::from_bytes([71; 16]);
        let rows = Arc::new(Rows::default());
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(rows.clone(), &row);
        shells.forget(id).await;
        let holders = scripted(vec![]);
        let mut folder = row.folder.clone();
        let weak = Arc::downgrade(&shells.0);
        assert_eq!(
            end_attempt(&weak, &holders, id, None, &mut folder).await,
            Ok(())
        );
    }

    /// A tab may close while the host is asked. The folder it was confirmed in
    /// must not stay withdrawn, or the session is never known to be over.
    #[tokio::test]
    async fn a_lookup_that_nobody_waits_for_gives_the_confirmation_back() {
        let id = HeldId::from_bytes([72; 16]);
        let rows = Arc::new(Rows::default());
        let mut row = ending_row(id, false);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(rows.clone(), &row);
        let (gate, asked) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let holders = HostHolders::new(Arc::new(Open {
            connection: Arc::new(ScriptedHost::gated(
                vec![("hold-list", whole(r#"{"folder":"/old","missing":false}"#))],
                gate,
                asked.clone(),
            )),
            helper: "/guard".into(),
            nonce: Arc::new(|| Ok([0; 32])),
        }));
        let dial = shells.dial(&holders, id, None, row.folder);
        let asking = tokio::spawn({
            let dial = dial.clone();
            async move { dial.orphan().await }
        });
        asked.notified().await;
        assert!(!rows.load().unwrap()[0].folder_confirmed);
        asking.abort();
        assert!(asking.await.unwrap_err().is_cancelled());
        let _turn = shells.lookup(id).lock_owned().await;
        assert!(rows.load().unwrap()[0].folder_confirmed);
    }

    /// A row of an older app has no confirmation. A folder that a list named
    /// is not replaced by the parent of a socket that still answers.
    #[tokio::test]
    async fn a_direct_connection_confirms_only_the_folder_of_its_socket() {
        let id = HeldId::from_bytes([69; 16]);
        for (known, confirmed, expected) in [
            (None, false, (Some("/old"), true)),
            (Some("/old"), false, (Some("/old"), true)),
            (Some("/new"), false, (Some("/new"), false)),
            (Some("/new"), true, (Some("/new"), true)),
        ] {
            let rows = Arc::new(Rows::default());
            let row = HostSession {
                folder: known.map(str::to_owned),
                folder_confirmed: confirmed,
                socket: Some("/old/session.sock".into()),
                ..ending_row(id, false)
            };
            let shells = shells_with(rows.clone(), &row);
            let mut host = ScriptedHost::new(vec![]);
            host.reachable = true;
            let holders = HostHolders::new(Arc::new(Open {
                connection: Arc::new(host),
                helper: "/guard".into(),
                nonce: Arc::new(|| Ok([0; 32])),
            }));
            let dial = shells.dial(&holders, id, row.socket, row.folder);
            assert!(dial.dial().await.is_ok());
            let saved = rows.load().unwrap().remove(0);
            assert_eq!(
                (saved.folder.as_deref(), saved.folder_confirmed),
                expected,
                "known: {known:?}, confirmed: {confirmed}"
            );
        }
    }

    #[tokio::test]
    async fn a_socket_folder_that_was_not_saved_is_saved_at_the_next_connection() {
        let id = HeldId::from_bytes([70; 16]);
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let row = HostSession {
            folder: None,
            folder_confirmed: false,
            socket: None,
            ..ending_row(id, false)
        };
        let shells = shells_with(store.clone(), &row);
        store.fail.store(true, Ordering::SeqCst);
        assert!(shells.note_socket(id, "/old/session.sock").await);
        assert_eq!(rows.load().unwrap()[0].folder, None);
        store.fail.store(false, Ordering::SeqCst);
        let mut host = ScriptedHost::new(vec![]);
        host.reachable = true;
        let holders = HostHolders::new(Arc::new(Open {
            connection: Arc::new(host),
            helper: "/guard".into(),
            nonce: Arc::new(|| Ok([0; 32])),
        }));
        let dial = shells.dial(&holders, id, Some("/old/session.sock".into()), None);
        assert!(dial.dial().await.is_ok());
        let saved = rows.load().unwrap().remove(0);
        assert_eq!(saved.folder.as_deref(), Some("/old"));
        assert!(saved.folder_confirmed);
    }

    #[tokio::test]
    async fn a_live_folder_retry_cannot_confirm_an_ending_row() {
        let id = HeldId::from_bytes([67; 16]);
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyNewFolderRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let mut row = ending_row(id, false);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(store.clone(), &row);
        store.fail.store(true, Ordering::SeqCst);
        assert!(!shells.remember_folder(id, "/new".into()).await);
        store.fail.store(false, Ordering::SeqCst);
        assert!(shells.mark_ending(id, true).await);
        // The close asks the host now, as its first step does.
        shells.suspend_folder(id).await.unwrap();
        assert!(shells.retry_discovered_folder(id, "/new".into()).await);
        let saved = rows.load().unwrap()[0].clone();
        assert!(saved.ending);
        assert!(!saved.folder_confirmed);
    }

    #[tokio::test]
    async fn a_learned_folder_replaces_the_socket_parent_at_every_lookup() {
        let id = HeldId::from_bytes([15; 16]);
        let folder = r#"{"folder":"/new","missing":false,"lost_is_over":true}"#;
        let rows = Arc::new(Rows::default());
        let mut row = ending_row(id, false);
        row.socket = Some("/old/x.sock".into());
        row.folder = Some("/new".into());
        // The learned folder was saved successfully before this lookup.
        row.folder_confirmed = true;
        let shells = shells_with(rows.clone(), &row);
        let holders = scripted(vec![("hold-list", whole(folder))]);
        let dial = shells.dial(&holders, id, row.socket.clone(), row.folder.clone());
        assert_eq!(dial.orphan().await.unwrap(), None);
        let holders = scripted(vec![
            ("hold-forget", whole("")),
            ("hold-list", whole(folder)),
        ]);
        let dial = shells.dial(&holders, id, row.socket.clone(), row.folder.clone());
        dial.clear_confirmed().await.unwrap();
        assert!(shells.known().is_empty());
        assert_eq!(rows.load().unwrap(), Vec::<HostSession>::new());

        let second = HeldId::from_bytes([16; 16]);
        let mut row = ending_row(second, true);
        row.socket = Some("/old/x.sock".into());
        row.folder = Some("/new".into());
        let rows = Arc::new(Rows::default());
        let shells = shells_with(rows, &row);
        let present = format!("{folder}\n{{\"id\":\"{second}\",\"state\":\"running\"}}");
        let mut close = Some("/new".to_owned());
        let holders = scripted(vec![
            ("hold-list", whole(&present)),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            ("hold-list", whole(folder)),
        ]);
        assert!(
            end_attempt(
                &Arc::downgrade(&shells.0),
                &holders,
                second,
                Some("/old/x.sock"),
                &mut close,
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn an_explicit_close_during_an_automatic_lookup_keeps_the_orphan() {
        let id = HeldId::from_bytes([17; 16]);
        let host_id = HostId::parse("test").unwrap();
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!(
            "{folder}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}"
        );
        let rows = Arc::new(Rows::default());
        let row = saved_row(id, false, false);
        rows.save(&row).unwrap();
        let gate = Arc::new(tokio::sync::Notify::new());
        let asked = Arc::new(tokio::sync::Notify::new());
        let host = Arc::new(ScriptedHost::gated(
            vec![
                ("hold-list", whole(&present)),
                ("hold-stop", whole("")),
                ("hold-forget", String::new()),
                ("hold-list", whole(folder)),
            ],
            gate.clone(),
            asked.clone(),
        ));
        let shells = shells_with_host(rows.clone(), host.clone());
        shells.known().push(row);
        shells.end_later(id, &host_id, true).await;
        asked.notified().await;
        shells.end_later(id, &host_id, false).await;
        let saved = rows.load().unwrap();
        assert!(saved[0].ending);
        assert!(
            saved[0].automatic,
            "a pending discovery keeps its preservation provenance"
        );
        gate.notify_one();
        wait_for_row(&rows, |saved| saved.len() == 1 && !saved[0].ending).await;
        assert_eq!(shells.known().len(), 1);
        assert!(!rows.load().unwrap()[0].automatic);
        let remaining = host.replies.lock().unwrap();
        assert_eq!(
            remaining.len(),
            3,
            "no stop, forget or follow-up list before acknowledgement"
        );
        assert_eq!(remaining.front().unwrap().0, "hold-stop");
    }

    /// The disk may refuse the confirmation that a failed try gives back.
    #[tokio::test]
    async fn the_next_try_saves_a_confirmation_that_could_not_be_given_back() {
        let id = HeldId::from_bytes([73; 16]);
        let rows = Arc::new(Rows::default());
        let store = Arc::new(FlakyRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(false),
        });
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let shells = shells_with(store.clone(), &row);
        let weak = Arc::downgrade(&shells.0);
        let (gate, asked) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let broken = || ("hold-list", "cut off".to_owned());
        let holders = HostHolders::new(Arc::new(Open {
            connection: Arc::new(ScriptedHost::gated(
                vec![broken(), broken()],
                gate.clone(),
                asked.clone(),
            )),
            helper: "/guard".into(),
            nonce: Arc::new(|| Ok([0; 32])),
        }));
        let mut folder = row.folder.clone();
        let (first, ()) =
            tokio::join!(end_attempt(&weak, &holders, id, None, &mut folder), async {
                asked.notified().await;
                store.fail.store(true, Ordering::SeqCst);
                gate.notify_one();
            });
        assert!(first.is_err());
        assert!(!rows.load().unwrap()[0].folder_confirmed);

        store.fail.store(false, Ordering::SeqCst);
        let mut folder = row.folder.clone();
        let second = end_attempt(&weak, &holders, id, None, &mut folder).await;
        assert!(second.is_err(), "the host still names nothing");
        assert_eq!(rows.load().unwrap(), vec![row]);
    }

    #[tokio::test]
    async fn an_explicit_ending_survives_a_late_preserving_clear() {
        let id = HeldId::from_bytes([18; 16]);
        let rows = Arc::new(Rows::default());
        let shells = shells_with(rows.clone(), &ending_row(id, false));
        assert!(shells.mark_ending(id, false).await);
        shells.clear_ending(id).await;
        let saved = rows.load().unwrap();
        assert_eq!(saved.len(), 1);
        assert!(saved[0].ending);
        assert!(!saved[0].automatic);
    }

    #[tokio::test]
    async fn a_failed_folder_write_is_tried_again_on_the_next_positive_check() {
        let id = HeldId::from_bytes([14; 16]);
        let rows = Arc::new(Rows::default());
        let row = ending_row(id, false);
        rows.save(&row).unwrap();
        let store = Arc::new(FlakyRows {
            inner: rows.clone(),
            fail: std::sync::atomic::AtomicBool::new(true),
        });
        let shells = HostShells::new(
            Arc::new(NoLinks),
            store.clone(),
            Arc::new(|_| Ok(Secret::from_bytes([0; 32]))),
            Arc::new(|| Ok([0; 32])),
            Arc::new(|_| Launch::HISTORY),
        )
        .unwrap();
        shells.0.known.lock().unwrap().push(row);
        shells.remember_folder(id, "/saved".into()).await;
        assert_eq!(shells.known()[0].folder.as_deref(), Some("/saved"));
        assert_eq!(rows.load().unwrap()[0].folder, None);
        store.fail.store(false, Ordering::SeqCst);
        shells.remember_folder(id, "/saved".into()).await;
        assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/saved"));
    }

    /// Existing exponential waits ask at 0, 2, 6, 14, 30 and 62 seconds.
    /// Only the last of these spans a full minute of inconclusive absence.
    async fn unconfirmed_retry_becomes_a_warning(rows: Arc<Rows>, automatic: bool) {
        let row = rows.load().unwrap().remove(0);
        let id = row.id.parse::<HeldId>().unwrap();
        let restarted = shells_with(rows.clone(), &row);
        let empty = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let holders = scripted(vec![("hold-list", whole(empty)); 8]);
        let started = tokio::time::Instant::now();
        tokio::time::timeout(
            Duration::from_secs(70),
            end_with(
                Arc::downgrade(&restarted.0),
                holders,
                id,
                row.socket.clone(),
                row.folder.clone(),
                automatic,
            ),
        )
        .await
        .expect("unconfirmed absence must eventually offer the retained warning");
        assert_eq!(started.elapsed(), Duration::from_secs(62));
        let saved = rows.load().unwrap().remove(0);
        assert!(!saved.ending);
        assert!(!saved.folder_confirmed);
        assert_eq!(saved.folder, row.folder);
        assert_eq!(saved.socket, row.socket);
        assert!(!restarted.0.ending.lock().unwrap().contains(&id));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_retry_after_failed_restore_and_restart_offers_a_warning() {
        for automatic in [false, true] {
            let id = HeldId::from_bytes([80; 16]);
            let rows = Arc::new(Rows::default());
            let store = Arc::new(FlakyRows {
                inner: rows.clone(),
                fail: std::sync::atomic::AtomicBool::new(false),
            });
            let mut row = ending_row(id, true);
            row.folder = Some("/old".into());
            row.folder_confirmed = true;
            row.automatic = automatic;
            let shells = shells_with(store.clone(), &row);
            let gate = Arc::new(tokio::sync::Notify::new());
            let asked = Arc::new(tokio::sync::Notify::new());
            let holders = HostHolders::new(Arc::new(Open {
                connection: Arc::new(ScriptedHost::gated(
                    vec![("hold-list", "cut off".into())],
                    gate.clone(),
                    asked.clone(),
                )),
                helper: "/guard".into(),
                nonce: Arc::new(|| Ok([0; 32])),
            }));
            let mut folder = row.folder.clone();
            let weak = Arc::downgrade(&shells.0);
            let (result, ()) =
                tokio::join!(end_attempt(&weak, &holders, id, None, &mut folder), async {
                    asked.notified().await;
                    store.fail.store(true, Ordering::SeqCst);
                    gate.notify_one();
                });
            assert!(result.is_err());
            assert!(!rows.load().unwrap()[0].folder_confirmed);
            drop(shells);
            unconfirmed_retry_becomes_a_warning(rows, automatic).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_retry_after_interrupted_lookup_and_restart_offers_a_warning() {
        for automatic in [false, true] {
            let id = HeldId::from_bytes([81; 16]);
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, true);
            row.folder = Some("/old".into());
            row.folder_confirmed = true;
            row.automatic = automatic;
            let shells = shells_with(rows.clone(), &row);
            let gate = Arc::new(tokio::sync::Notify::new());
            let asked = Arc::new(tokio::sync::Notify::new());
            let holders = HostHolders::new(Arc::new(Open {
                connection: Arc::new(ScriptedHost::gated(
                    vec![("hold-list", whole(""))],
                    gate,
                    asked.clone(),
                )),
                helper: "/guard".into(),
                nonce: Arc::new(|| Ok([0; 32])),
            }));
            let mut folder = row.folder.clone();
            let weak = Arc::downgrade(&shells.0);
            let attempt = end_attempt(&weak, &holders, id, None, &mut folder);
            tokio::pin!(attempt);
            tokio::select! {
                result = &mut attempt => panic!("lookup unexpectedly finished: {result:?}"),
                () = asked.notified() => {}
            }
            assert!(!rows.load().unwrap()[0].folder_confirmed);
            // A fresh registry reads only durable evidence, as after process exit.
            unconfirmed_retry_becomes_a_warning(rows, automatic).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_dial_reconnects_when_discovery_returns_within_the_minute() {
        let id = HeldId::from_bytes([82; 16]);
        let rows = Arc::new(Rows::default());
        let mut row = ending_row(id, false);
        row.folder = Some("/old".into());
        let shells = shells_with(rows.clone(), &row);
        let empty = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let present = format!("{empty}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let holders = scripted(vec![
            ("hold-list", whole(empty)),
            ("hold-list", whole(empty)),
            ("hold-list", whole(&present)),
            ("hold-connect", String::new()),
        ]);
        let dial = shells.dial(&holders, id, None, row.folder.clone());
        for _ in 0..2 {
            assert!(matches!(dial.dial().await, Err(DialError::Io(_))));
            tokio::time::advance(Duration::from_secs(20)).await;
        }
        assert!(dial.dial().await.is_ok());
        assert_eq!(rows.load().unwrap().len(), 1);
        assert!(rows.load().unwrap()[0].folder_confirmed);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_dial_eventually_shows_a_warning_without_starting_a_shell() {
        let id = HeldId::from_bytes([83; 16]);
        let rows = Arc::new(Rows::default());
        let mut row = ending_row(id, false);
        row.folder = Some("/old".into());
        row.automatic = true;
        rows.save(&row).unwrap();
        let empty = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let host = Arc::new(ScriptedHost::new(vec![("hold-list", whole(empty)); 80]));
        let shells = shells_with_host(rows.clone(), host.clone());
        let sessions = SessionManager::new(crate::SessionConfig::default());
        assert!(shells.restore(&sessions, None).await);
        let shown = SessionId::new(u128::from_be_bytes(*id.as_bytes()));
        let started = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(70), async {
            loop {
                if sessions
                    .list()
                    .iter()
                    .any(|one| one.id == shown && one.end.is_some())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("persistent unconfirmed absence must offer a warning");
        assert!(started.elapsed() >= Duration::from_secs(60));
        assert!(started.elapsed() < Duration::from_secs(64));
        let attached = sessions
            .attach_view(shown, Arc::new(Views::default()))
            .await
            .unwrap();
        assert!(attached.recovery);
        row.automatic = false;
        assert_eq!(rows.load().unwrap(), vec![row]);
        assert_eq!(sessions.list().len(), 1);
        // All scripted commands were lists: no stop, forget, connect or launch.
        {
            let mut replies = host.replies.lock().unwrap();
            replies.clear();
            replies.extend([
                ("hold-forget --told", whole("")),
                ("hold-forget --told", whole("")),
                ("hold-list", whole(empty)),
            ]);
            *host.stall.lock().unwrap() = Some("hold-forget --told");
        }
        assert!(
            sessions
                .confirm_display(shown, attached.view)
                .await
                .is_err()
        );
        assert_eq!(rows.load().unwrap().len(), 1);
        sessions
            .confirm_display(shown, attached.view)
            .await
            .unwrap();
        assert_eq!(rows.load().unwrap(), Vec::<HostSession>::new());
        assert_eq!(
            sessions.list().len(),
            1,
            "acknowledgement need not close the tab"
        );
    }

    /// Restores `row` and says when its session ended, if it did in `within`.
    async fn reconnect_ends(
        row: &HostSession,
        host: Arc<ScriptedHost>,
        within: Duration,
    ) -> Option<Duration> {
        let rows = Arc::new(Rows::default());
        rows.save(row).unwrap();
        let shells = shells_with_host(rows.clone(), host);
        let sessions = SessionManager::new(crate::SessionConfig::default());
        let started = tokio::time::Instant::now();
        assert!(shells.restore(&sessions, None).await);
        let ended = tokio::time::timeout(within, async {
            while sessions.list().iter().all(|one| one.end.is_none()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            started.elapsed()
        });
        let ended = ended.await.ok();
        assert_eq!(sessions.list().len(), 1);
        assert_eq!(rows.load().unwrap().len(), 1);
        ended
    }

    #[tokio::test(start_paused = true)]
    async fn a_reconnect_without_any_known_folder_goes_on_without_a_warning() {
        let row = ending_row(HeldId::from_bytes([90; 16]), false);
        let empty = |folder| {
            let line = format!("{{\"folder\":\"{folder}\",\"missing\":false}}");
            ("hold-list", whole(&line))
        };
        // It asks every two seconds.
        let replies = ["/old", "/other"].repeat(100).into_iter().map(empty);
        let host = Arc::new(ScriptedHost::new(replies.collect()));
        let ended = reconnect_ends(&row, host.clone(), Duration::from_secs(180)).await;
        assert_eq!(ended, None);
        assert!(
            host.replies.lock().unwrap().len() < 150,
            "it goes on asking"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_reconnect_starts_the_minute_again_after_a_silent_list() {
        let mut row = ending_row(HeldId::from_bytes([91; 16]), false);
        row.folder = Some("/old".into());
        let empty = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        let host = Arc::new(ScriptedHost::new(vec![("hold-list", whole(empty)); 80]));
        let started = tokio::time::Instant::now();
        tokio::spawn({
            let host = host.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(50)).await;
                *host.stall.lock().unwrap() = Some("hold-list");
            }
        });
        let ended = reconnect_ends(&row, host.clone(), Duration::from_secs(180)).await;
        let ended = ended.expect("the new minute ends too");
        let asks = host.asks.lock().unwrap();
        let mut after = asks.iter().skip_while(|(_, silent)| !silent);
        assert!(
            after.next().is_some(),
            "it ended before the silence: {ended:?}"
        );
        // The host answers it at once, so it is also when the reply came.
        let (fresh, _) = after.next().expect("a list after the silent one");
        let minute = (started + ended).duration_since(*fresh);
        assert!(minute >= Duration::from_secs(60), "{minute:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_retry_resets_its_minute_after_an_unrelated_answer() {
        let empty = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        for answer in [
            whole(&format!("{empty}\n{{\"more\":true}}")),
            whole(r#"{"folder":"/elsewhere","missing":false}"#),
            whole(r#"{"folder":"/old","missing":true}"#),
            "cut off".into(),
        ] {
            let id = HeldId::from_bytes([84; 16]);
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, true);
            row.folder = Some("/old".into());
            let shells = shells_with(rows.clone(), &row);
            let mut replies = vec![("hold-list", whole(empty)); 4];
            replies.push(("hold-list", answer)); // At 30 seconds: reset.
            replies.extend(vec![("hold-list", whole(empty)); 4]);
            let started = tokio::time::Instant::now();
            tokio::time::timeout(
                Duration::from_secs(190),
                end(
                    Arc::downgrade(&shells.0),
                    scripted(replies),
                    id,
                    None,
                    row.folder,
                ),
            )
            .await
            .unwrap();
            // The new series starts at 62, then 122 and 182: three observations.
            assert_eq!(started.elapsed(), Duration::from_secs(182));
            assert!(!rows.load().unwrap()[0].ending);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_dial_resets_its_minute_after_an_unrelated_answer() {
        let empty = r#"{"folder":"/old","missing":false,"lost_is_over":true}"#;
        for answer in [
            whole(&format!("{empty}\n{{\"more\":true}}")),
            whole(r#"{"folder":"/elsewhere","missing":false}"#),
            "cut off".into(),
        ] {
            let id = HeldId::from_bytes([85; 16]);
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, false);
            row.folder = Some("/old".into());
            let shells = shells_with(rows, &row);
            let mut replies = vec![("hold-list", whole(empty)); 2];
            replies.push(("hold-list", answer));
            replies.extend(vec![("hold-list", whole(empty)); 4]);
            let holders = scripted(replies);
            let dial = shells.dial(&holders, id, None, row.folder);
            for _ in 0..3 {
                assert!(matches!(dial.dial().await, Err(DialError::Io(_))));
                tokio::time::advance(Duration::from_secs(10)).await;
            }
            tokio::time::advance(Duration::from_secs(30)).await;
            for _ in 0..2 {
                assert!(matches!(dial.dial().await, Err(DialError::Io(_))));
                tokio::time::advance(Duration::from_secs(30)).await;
            }
            assert!(matches!(dial.dial().await, Err(DialError::Gone)));
            assert!(dial.orphan().await.is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_retry_keeps_an_unsaved_moved_survivor_for_human_review() {
        for automatic in [false, true] {
            for partial in [false, true] {
                for socket_only in [false, true] {
                    let id = HeldId::from_bytes([86; 16]);
                    let rows = Arc::new(Rows::default());
                    let store = Arc::new(FlakyNewFolderRows {
                        inner: rows.clone(),
                        fail: std::sync::atomic::AtomicBool::new(true),
                    });
                    let mut row = ending_row(id, true);
                    row.automatic = automatic;
                    row.socket = Some("/old/one.sock".into());
                    row.folder = (!socket_only).then(|| "/old".into());
                    row.folder_confirmed = !socket_only;
                    let shells = shells_with(store, &row);
                    let present = format!(
                        "{{\"folder\":\"/new\",\"missing\":false}}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}{}",
                        if partial { "\n{\"more\":true}" } else { "" }
                    );
                    let holders = scripted(vec![("hold-list", whole(&present))]);
                    let mut folder = Some("/old".into());
                    assert!(
                        end_attempt(
                            &Arc::downgrade(&shells.0),
                            &holders,
                            id,
                            row.socket.as_deref(),
                            &mut folder
                        )
                        .await
                        .is_err()
                    );
                    drop(shells);
                    // Even after the minute, only ending changes; no stop/forget.
                    unconfirmed_retry_becomes_a_warning(rows, automatic).await;
                }
            }
        }
    }

    fn ending_row(id: HeldId, ending: bool) -> HostSession {
        HostSession {
            id: id.to_string(),
            host: "test".into(),
            identity: None,
            user: "test".into(),
            address: "localhost".into(),
            port: 22,
            socket: None,
            folder: None,
            folder_confirmed: false,
            helper: None,
            note: HeldNote::default(),
            ending,
            automatic: false,
        }
    }

    fn shells_with(store: Arc<dyn HostSessionStore>, row: &HostSession) -> HostShells {
        store.save(row).unwrap();
        let shells = HostShells::new(
            Arc::new(NoLinks),
            store,
            Arc::new(|_| Ok(Secret::from_bytes([0; 32]))),
            Arc::new(|| Ok([0; 32])),
            Arc::new(|_| Launch::HISTORY),
        )
        .unwrap();
        shells.known().push(row.clone());
        shells
    }

    /// A partial list may leave the session out. The host is asked to end it
    /// when the list is of its confirmed folder, and only a helper that says
    /// what it could not tell is believed.
    #[tokio::test]
    async fn a_session_that_a_partial_list_leaves_out_is_ended_in_its_own_folder() {
        for (listed, sure, ended) in [
            ("/saved", true, true),
            ("/saved", false, false),
            ("/elsewhere", true, false),
        ] {
            let id = HeldId::from_bytes([25; 16]);
            let list = format!(
                "{{\"folder\":\"{listed}\",\"missing\":false,\"lost_is_over\":{sure}}}\n{{\"more\":true}}"
            );
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, true);
            row.folder = Some("/saved".into());
            row.folder_confirmed = true;
            let shells = shells_with(rows.clone(), &row);
            let mut script = vec![("hold-list", whole(&list))];
            if listed == "/saved" {
                script.push(("hold-stop", whole("")));
                if sure {
                    script.push(("hold-forget", whole("")));
                }
                script.push(("hold-list", whole(&list)));
            }
            let mut folder = row.folder.clone();
            let holders = scripted(script);
            let result =
                end_attempt(&Arc::downgrade(&shells.0), &holders, id, None, &mut folder).await;
            assert_eq!(result.is_ok(), ended, "{listed}, sure: {sure}, {result:?}");
            assert_eq!(folder.as_deref(), Some("/saved"));
        }
    }

    /// A modern stop may end an orphan too: omission is not permission to
    /// dispatch it for an automatic close whose warning nobody has read.
    #[tokio::test]
    async fn an_automatic_partial_inventory_keeps_omitted_survivors_until_discovery() {
        let mut pending = Vec::new();
        for saved_socket in [false, true] {
            let id = HeldId::from_bytes([68; 16]);
            let rows = Arc::new(Rows::default());
            let mut row = ending_row(id, true);
            row.automatic = true;
            if saved_socket {
                row.socket = Some("/saved/one.sock".into());
            } else {
                row.folder = Some("/saved".into());
                row.folder_confirmed = true;
            }
            let shells = shells_with(rows.clone(), &row);
            let partial = r#"{"folder":"/saved","missing":false,"lost_is_over":true}
{"more":true}"#;
            let host = Arc::new(ScriptedHost::new(vec![
                ("hold-list", whole(partial)),
                ("hold-stop", whole("")),
                ("hold-forget", whole("")),
                ("hold-list", whole(partial)),
            ]));
            let holders = HostHolders::new(Arc::new(Open {
                connection: host.clone(),
                helper: "/guard".into(),
                nonce: Arc::new(|| Ok([0; 32])),
            }));
            let mut folder = row.folder.clone();
            let outcome = end_attempt_with(
                &Arc::downgrade(&shells.0),
                &holders,
                id,
                row.socket.as_deref(),
                &mut folder,
                true,
            )
            .await;
            let commands_left = host.replies.lock().unwrap().len();
            pending.push((saved_socket, outcome.is_err(), commands_left));
            // The folder of its socket is written down with the row.
            row.folder = Some("/saved".into());
            row.folder_confirmed = true;
            assert_eq!(rows.load().unwrap(), vec![row.clone()]);
            drop(shells);

            // The next discovery after a fresh registry must recover this PID,
            // rather than treating the omitted session as an ordinary end.
            let restarted = shells_with(rows.clone(), &row);
            let present = format!(
                "{{\"folder\":\"/saved\",\"missing\":false,\"lost_is_over\":true}}\n{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}"
            );
            let holders = scripted(vec![("hold-list", whole(&present))]);
            let mut folder = row.folder.clone();
            let outcome = end_attempt_with(
                &Arc::downgrade(&restarted.0),
                &holders,
                id,
                row.socket.as_deref(),
                &mut folder,
                true,
            )
            .await
            .unwrap();
            assert!(matches!(outcome, EndResult::KeptWarning));
            let saved = rows.load().unwrap()[0].clone();
            assert!(!saved.ending);
            let holders = scripted(vec![("hold-list", whole(&present))]);
            let restored = shells_with(rows.clone(), &saved);
            let dial = restored.dial(&holders, id, saved.socket, saved.folder);
            assert_eq!(dial.orphan().await.unwrap(), Some(4711));
            assert_eq!(rows.load().unwrap().len(), 1);
        }
        assert!(
            pending
                .iter()
                .all(|(_, refused, left)| *refused && *left == 3),
            "{pending:?}"
        );
    }

    /// Only a list that has the session tells which folder is its own.
    #[tokio::test(start_paused = true)]
    async fn a_pending_close_learns_no_folder_from_a_list_without_its_session() {
        let id = HeldId::from_bytes([4; 16]);
        let rows = Arc::new(Rows::default());
        let shells = shells_with(rows.clone(), &ending_row(id, true));
        let saved = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!("{saved}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let holders = scripted(vec![
            (
                "hold-list",
                whole(
                    "{\"folder\":\"/elsewhere\",\"missing\":false,\"lost_is_over\":true}\n{\"more\":true}",
                ),
            ),
            ("hold-list", whole(&present)),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            ("hold-list", whole(saved)),
        ]);
        let weak = Arc::downgrade(&shells.0);
        let mut folder = None;
        assert!(
            end_attempt(&weak, &holders, id, None, &mut folder)
                .await
                .is_err()
        );
        assert_eq!(folder, None);
        assert_eq!(rows.load().unwrap()[0].folder, None);
        assert_eq!(
            end_attempt(&weak, &holders, id, None, &mut folder).await,
            Ok(())
        );
        assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/saved"));
    }

    /// A row of a session that is not ending takes long to write.
    #[derive(Default)]
    struct SlowRows(Rows);
    impl HostSessionStore for SlowRows {
        fn load(&self) -> io::Result<Vec<HostSession>> {
            self.0.load()
        }
        fn save(&self, row: &HostSession) -> io::Result<()> {
            if !row.ending {
                let (_open, never) = std::sync::mpsc::channel::<()>();
                let _ = never.recv_timeout(Duration::from_millis(200));
            }
            self.0.save(row)
        }
        fn remove(&self, id: &str) -> io::Result<()> {
            self.0.remove(id)
        }
        fn helped(&self) -> Vec<String> {
            Vec::new()
        }
        fn set_helped(&self, _: &[String]) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_folder_written_late_undoes_neither_a_close_nor_a_removal() {
        let id = HeldId::from_bytes([5; 16]);
        for removed in [false, true] {
            let rows = Arc::new(SlowRows::default());
            let shells = shells_with(rows.clone(), &ending_row(id, false));
            let late = HostShells(Arc::clone(&shells.0));
            let late = tokio::spawn(async move { late.remember_folder(id, "/saved".into()).await });
            tokio::time::sleep(Duration::from_millis(50)).await;
            if removed {
                shells.remove(id).await.unwrap();
            } else {
                assert!(shells.mark_ending(id, false).await);
            }
            late.await.unwrap();
            let saved = rows.load().unwrap();
            if removed {
                assert_eq!(saved, []);
            } else {
                assert!(saved[0].ending);
                assert_eq!(saved[0].folder.as_deref(), Some("/saved"));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_close_survives_missing_folders_at_either_lookup() {
        let id = HeldId::from_bytes([1; 16]);
        let folder = r#"{"folder":"/saved","missing":false,"lost_is_over":true}"#;
        let present = format!("{folder}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        for socket in [None, Some(format!("/saved/{id}.sock"))] {
            for last in [false, true] {
                for absent in [
                    r#"{"folder":"/saved","missing":true,"lost_is_over":true}"#,
                    r#"{"folder":"/elsewhere","missing":false,"lost_is_over":true}"#,
                ] {
                    // Without an original folder or socket, a first lookup of
                    // a different folder cannot yet be recognized as different.
                    if !last && socket.is_none() && absent.contains("elsewhere") {
                        continue;
                    }
                    let mut replies = Vec::new();
                    if last {
                        replies.extend([
                            ("hold-list", whole(&present)),
                            ("hold-stop", whole("")),
                            ("hold-forget", whole("")),
                        ]);
                    }
                    replies.push(("hold-list", whole(absent)));
                    replies.push(("hold-list", whole(folder)));
                    let holders = scripted(replies);
                    let rows = Arc::new(Rows::default());
                    let shells = HostShells::new(
                        Arc::new(NoLinks),
                        rows.clone(),
                        Arc::new(|_| Ok(Secret::from_bytes([0; 32]))),
                        Arc::new(|| Ok([0; 32])),
                        Arc::new(|_| Launch::HISTORY),
                    )
                    .unwrap();
                    let row = HostSession {
                        id: id.to_string(),
                        host: "test".into(),
                        identity: None,
                        user: "test".into(),
                        address: "localhost".into(),
                        port: 22,
                        socket: socket.clone(),
                        folder: None,
                        folder_confirmed: false,
                        helper: None,
                        note: HeldNote::default(),
                        ending: true,
                        automatic: false,
                    };
                    rows.save(&row).unwrap();
                    shells.0.known.lock().unwrap().push(row);
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        end(
                            Arc::downgrade(&shells.0),
                            holders.clone(),
                            id,
                            socket.clone(),
                            None,
                        ),
                    )
                    .await;
                    assert_eq!(
                        shells.known().len(),
                        1,
                        "{socket:?}, final {last}, {absent}"
                    );
                    assert!(rows.load().unwrap()[0].ending);
                    let mut folder = rows.load().unwrap()[0].folder.clone();
                    if folder.is_none() {
                        // Nothing ever said where it was: an empty folder is
                        // no proof that it is over.
                        let weak = Arc::downgrade(&shells.0);
                        let tried = end_attempt(&weak, &holders, id, None, &mut folder);
                        assert!(tried.await.is_err(), "final {last}, {absent}");
                        assert_eq!(rows.load().unwrap().len(), 1);
                        continue;
                    }
                    end(
                        Arc::downgrade(&shells.0),
                        holders,
                        id,
                        socket.clone(),
                        folder,
                    )
                    .await;
                    assert!(shells.known().is_empty());
                    assert_eq!(rows.load().unwrap(), []);
                }
            }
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
        /// It says it ended the session, but the list still cannot tell.
        ClaimsEnds,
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
        /// An older list does not turn its orphaned row into a lost row.
        keep_orphaned: std::sync::atomic::AtomicBool,
        /// Its forget removes the record, as an older helper can.
        forget_erases: std::sync::atomic::AtomicBool,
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
                keep_orphaned: std::sync::atomic::AtomicBool::new(false),
                forget_erases: std::sync::atomic::AtomicBool::new(false),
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

        fn forgets(&self) -> usize {
            self.0.forgets.load(Ordering::SeqCst)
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
                    let keep = self.0.keep_orphaned.load(Ordering::SeqCst);
                    let state = if older && !keep && state == "orphaned" {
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
                if self.0.forget_erases.load(Ordering::SeqCst) {
                    *state = None;
                }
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
                Stop::ClaimsEnds => WHOLE.into(),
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
            // Success on the third attempt must not be given up on.
            (&[Refused, Refused, Ends], None),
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
                shells.end_later(id, &saved.id, false).await;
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

    /// A legacy helper may erase an unknown loss on forget. If the stop says
    /// it is over but the list still cannot tell, it must not be forgotten.
    #[tokio::test(start_paused = true)]
    async fn a_legacy_helper_cannot_destroy_an_ambiguous_loss_before_forget() {
        use Stop::ClaimsEnds;
        for (state, keep_orphaned) in [("lost", false), ("orphaned", true)] {
            let what = format!("legacy {state}");
            let host = FakeHost::new(Some(state), &[ClaimsEnds; 3]);
            host.0.older.store(true, Ordering::SeqCst);
            host.0.keep_orphaned.store(keep_orphaned, Ordering::SeqCst);
            host.0.forget_erases.store(true, Ordering::SeqCst);
            *host.0.pid.lock().unwrap() = None;
            let store = Arc::new(PausedStore::default());
            store.go(true);
            let shells = shells(Arc::new(host.clone()), &store);
            let saved = saved_host();
            let id = HeldId::from_bytes([1; 16]);
            let mut record = HostSession::new(id, &saved, &HeldNote::default());
            record.helper = Some("0.0.6".to_owned());
            shells.save(record).await.unwrap();
            shells.end_later(id, &saved.id, false).await;
            let over = async {
                while store.ending() == Some(true) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            let over = tokio::time::timeout(Duration::from_secs(300), over).await;
            assert!(over.is_ok(), "{what}: it is tried for ever");
            assert_eq!(host.forgets(), 0, "{what}: hidden record is not erased");
            assert_eq!(
                *host.0.state.lock().unwrap(),
                Some(state),
                "{what}: the session's record stays"
            );
            assert!(
                store
                    .load()
                    .unwrap()
                    .iter()
                    .any(|one| one.id == id.to_string()),
                "{what}: the local row stays for the next start"
            );
        }
    }

    /// A legacy refusal keeps the newly observed folder, and an empty old
    /// folder cannot clear the pending row after a restart.
    #[tokio::test(start_paused = true)]
    async fn a_legacy_refusal_keeps_the_new_folder_when_an_old_folder_cannot_clear_it() {
        use Stop::ClaimsEnds;
        let host = FakeHost::new(Some("lost"), &[ClaimsEnds; 3]);
        host.0.older.store(true, Ordering::SeqCst);
        host.0.forget_erases.store(true, Ordering::SeqCst);
        *host.0.pid.lock().unwrap() = None;
        let store = Arc::new(PausedStore::default());
        store.go(true);
        let shells = shells(Arc::new(host.clone()), &store);
        let saved = saved_host();
        let id = HeldId::from_bytes([1; 16]);
        let mut record = HostSession::new(id, &saved, &HeldNote::default());
        record.folder = Some("/old".into());
        record.helper = Some("0.0.6".to_owned());
        shells.save(record).await.unwrap();
        shells.end_later(id, &saved.id, false).await;
        let over = async {
            while store.ending() == Some(true) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let over = tokio::time::timeout(Duration::from_secs(300), over).await;
        assert!(over.is_ok(), "it is tried for ever");
        assert_eq!(host.forgets(), 0, "the ambiguous record is not erased");
        assert_eq!(*host.0.state.lock().unwrap(), Some("lost"));
        let persisted = store.load().unwrap().remove(0);
        assert_eq!(persisted.folder.as_deref(), Some("/h"));
        assert!(!persisted.folder_confirmed);
        assert!(!persisted.ending);

        let fresh_rows = Arc::new(Rows::default());
        let restarted = shells_with(fresh_rows.clone(), &persisted);
        let holders = scripted(vec![(
            "hold-list",
            whole(r#"{"folder":"/old","missing":false,"lost_is_over":true}"#),
        )]);
        let _ = tokio::time::timeout(
            Duration::from_millis(1),
            end(
                Arc::downgrade(&restarted.0),
                holders,
                id,
                persisted.socket.clone(),
                persisted.folder.clone(),
            ),
        )
        .await;
        assert_eq!(fresh_rows.load().unwrap(), vec![persisted]);
        assert_eq!(restarted.known().len(), 1);
    }

    struct GatedSave {
        ok: bool,
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    struct GatedSaveHandle {
        entered: std::sync::mpsc::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
    }

    fn gated_saves(outcomes: &[bool]) -> (Vec<GatedSave>, Vec<GatedSaveHandle>) {
        let mut saves = Vec::new();
        let mut handles = Vec::new();
        for &ok in outcomes {
            let (entered, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release) = std::sync::mpsc::channel();
            saves.push(GatedSave {
                ok,
                entered,
                release,
            });
            handles.push(GatedSaveHandle {
                entered: entered_rx,
                release: release_tx,
            });
        }
        (saves, handles)
    }

    struct GatedStore {
        rows: Mutex<Vec<HostSession>>,
        gates: Mutex<std::collections::VecDeque<GatedSave>>,
        saves: std::sync::atomic::AtomicUsize,
    }

    impl GatedStore {
        fn new(rows: Vec<HostSession>, gates: Vec<GatedSave>) -> Self {
            Self {
                rows: Mutex::new(rows),
                gates: Mutex::new(gates.into()),
                saves: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn rows(&self) -> Vec<HostSession> {
            self.rows.lock().unwrap().clone()
        }

        fn saves(&self) -> usize {
            self.saves.load(Ordering::SeqCst)
        }
    }

    impl HostSessionStore for GatedStore {
        fn load(&self) -> io::Result<Vec<HostSession>> {
            Ok(self.rows())
        }

        fn save(&self, row: &HostSession) -> io::Result<()> {
            let gate = self
                .gates
                .lock()
                .unwrap()
                .pop_front()
                .expect("an expected save");
            self.saves.fetch_add(1, Ordering::SeqCst);
            let _ = gate.entered.send(());
            gate.release
                .recv()
                .map_err(|_| io::Error::other("the save gate closed"))?;
            if !gate.ok {
                return Err(io::Error::other("disk full"));
            }
            let mut rows = self.rows.lock().unwrap();
            rows.retain(|one| one.id != row.id);
            rows.push(row.clone());
            Ok(())
        }

        fn remove(&self, id: &str) -> io::Result<()> {
            self.rows.lock().unwrap().retain(|one| one.id != id);
            Ok(())
        }

        fn helped(&self) -> Vec<String> {
            Vec::new()
        }

        fn set_helped(&self, _: &[String]) -> io::Result<()> {
            Ok(())
        }
    }

    fn gated_shells(store: &Arc<GatedStore>, row: &HostSession) -> HostShells {
        let store: Arc<dyn HostSessionStore> = store.clone();
        let shells = HostShells::new(
            Arc::new(NoLinks),
            store,
            Arc::new(|_| Ok(Secret::from_bytes([0; 32]))),
            Arc::new(|| Ok([0; 32])),
            Arc::new(|_| Launch::HISTORY),
        )
        .unwrap();
        shells.known().push(row.clone());
        shells
    }

    fn unsaved_has(shells: &HostShells, id: HeldId) -> bool {
        shells.0.unsaved_folders.lock().unwrap().contains(&id)
    }

    fn poll_pinned<F: Future>(fut: &mut std::pin::Pin<Box<F>>) -> std::task::Poll<F::Output> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        fut.as_mut().poll(&mut cx)
    }

    fn drive_pinned<F: Future>(fut: &mut std::pin::Pin<Box<F>>) -> F::Output {
        loop {
            if let std::task::Poll::Ready(value) = poll_pinned(fut) {
                return value;
            }
            std::thread::yield_now();
        }
    }

    fn drive_to_gate_or_done<F: Future>(
        fut: &mut std::pin::Pin<Box<F>>,
        gate: &GatedSaveHandle,
    ) -> Option<F::Output> {
        loop {
            if let std::task::Poll::Ready(value) = poll_pinned(fut) {
                return Some(value);
            }
            if gate.entered.try_recv().is_ok() {
                return None;
            }
            std::thread::yield_now();
        }
    }

    fn finish_second<F: Future>(
        second: &mut std::pin::Pin<Box<F>>,
        handle: &GatedSaveHandle,
    ) -> F::Output {
        if let Some(value) = drive_to_gate_or_done(second, handle) {
            return value;
        }
        let _ = handle.release.send(());
        drive_pinned(second)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_gated_confirmed_folder_failure_finishes_before_the_next_writer() {
        let id = HeldId::from_bytes([31; 16]);
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let (gates, handles) = gated_saves(&[false, true]);
        let store = Arc::new(GatedStore::new(vec![row.clone()], gates));
        let shells = gated_shells(&store, &row);

        let mut first = Box::pin(shells.remember_folder(id, "/new".into()));
        assert!(matches!(poll_pinned(&mut first), std::task::Poll::Pending));
        handles[0].entered.recv().unwrap();
        let mut second = Box::pin(shells.remember_folder(id, "/new".into()));
        assert!(matches!(poll_pinned(&mut second), std::task::Poll::Pending));
        handles[0].release.send(()).unwrap();

        let second_result = finish_second(&mut second, &handles[1]);
        let first_result = drive_pinned(&mut first);
        assert!(second_result, "the later observation reports success");
        assert!(!first_result, "the failed save reports failure");
        assert_eq!(store.saves(), 2, "the later observation writes again");
        let durable = store.rows();
        assert_eq!(durable[0].folder.as_deref(), Some("/new"));
        assert!(durable[0].folder_confirmed);
        let known = shells.known();
        assert_eq!(known[0].folder.as_deref(), Some("/new"));
        assert!(known[0].folder_confirmed);
        assert!(!unsaved_has(&shells, id));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_gated_unconfirmed_folder_failure_finishes_before_the_next_writer() {
        let id = HeldId::from_bytes([32; 16]);
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let (gates, handles) = gated_saves(&[false, true]);
        let store = Arc::new(GatedStore::new(vec![row.clone()], gates));
        let shells = gated_shells(&store, &row);

        let mut first = Box::pin(shells.remember_folder_unconfirmed(id, "/new".into()));
        assert!(matches!(poll_pinned(&mut first), std::task::Poll::Pending));
        handles[0].entered.recv().unwrap();
        let mut second = Box::pin(shells.remember_folder_unconfirmed(id, "/new".into()));
        assert!(matches!(poll_pinned(&mut second), std::task::Poll::Pending));
        handles[0].release.send(()).unwrap();

        let second_result = finish_second(&mut second, &handles[1]);
        let first_result = drive_pinned(&mut first);
        assert!(second_result, "the later observation reports success");
        assert!(!first_result, "the failed save reports failure");
        assert_eq!(store.saves(), 2, "the later observation writes again");
        let durable = store.rows();
        assert_eq!(durable[0].folder.as_deref(), Some("/new"));
        assert!(!durable[0].folder_confirmed);
        let known = shells.known();
        assert_eq!(known[0].folder.as_deref(), Some("/new"));
        assert!(!known[0].folder_confirmed);
        assert!(!unsaved_has(&shells, id));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_gated_late_failed_automatic_ending_does_not_roll_back_a_newer_explicit_one() {
        let id = HeldId::from_bytes([33; 16]);
        let mut row = ending_row(id, false);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let (gates, handles) = gated_saves(&[false, true]);
        let store = Arc::new(GatedStore::new(vec![row.clone()], gates));
        let shells = gated_shells(&store, &row);

        let mut automatic = Box::pin(shells.mark_ending(id, true));
        assert!(matches!(
            poll_pinned(&mut automatic),
            std::task::Poll::Pending
        ));
        handles[0].entered.recv().unwrap();
        let mut explicit = Box::pin(shells.mark_ending(id, false));
        assert!(matches!(
            poll_pinned(&mut explicit),
            std::task::Poll::Pending
        ));
        handles[0].release.send(()).unwrap();

        let explicit_result = finish_second(&mut explicit, &handles[1]);
        let automatic_result = drive_pinned(&mut automatic);
        assert!(explicit_result, "the explicit ending succeeds");
        assert!(
            !automatic_result,
            "the failed automatic ending reports failure"
        );
        assert_eq!(store.saves(), 2);
        let durable = store.rows();
        assert!(durable[0].ending);
        assert!(!durable[0].automatic);
        assert!(durable[0].folder_confirmed);
        let known = shells.known();
        assert!(known[0].ending, "the newer explicit ending stays in memory");
        assert!(!known[0].automatic);
        assert!(known[0].folder_confirmed);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_gated_cancelled_folder_save_keeps_ownership_until_outcome_is_final() {
        let id = HeldId::from_bytes([34; 16]);
        let mut row = ending_row(id, true);
        row.folder = Some("/old".into());
        row.folder_confirmed = true;
        let (gates, handles) = gated_saves(&[false, true]);
        let store = Arc::new(GatedStore::new(vec![row.clone()], gates));
        let shells = gated_shells(&store, &row);

        let mut first = Box::pin(shells.remember_folder(id, "/new".into()));
        assert!(matches!(poll_pinned(&mut first), std::task::Poll::Pending));
        handles[0].entered.recv().unwrap();
        drop(first);

        let mut second = Box::pin(shells.remember_folder(id, "/new".into()));
        assert!(
            matches!(poll_pinned(&mut second), std::task::Poll::Pending),
            "the held blocking write still owns the session"
        );
        assert_eq!(store.saves(), 1);
        handles[0].release.send(()).unwrap();
        let second_result = finish_second(&mut second, &handles[1]);
        assert!(second_result, "the later observation writes and succeeds");
        assert_eq!(
            store.saves(),
            2,
            "the cancelled save's outcome was final first"
        );
        let durable = store.rows();
        assert_eq!(durable[0].folder.as_deref(), Some("/new"));
        assert!(durable[0].folder_confirmed);
        let known = shells.known();
        assert_eq!(known[0].folder.as_deref(), Some("/new"));
        assert!(known[0].folder_confirmed);
        assert!(!unsaved_has(&shells, id));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_folder_is_not_confirmed_while_its_write_is_still_held() {
        for ok in [true, false] {
            let id = HeldId::from_bytes([35; 16]);
            let mut row = ending_row(id, true);
            row.folder = Some("/old".into());
            row.folder_confirmed = true;
            let (gates, handles) = gated_saves(&[ok]);
            let store = Arc::new(GatedStore::new(vec![row.clone()], gates));
            let shells = gated_shells(&store, &row);

            let mut save = Box::pin(shells.remember_folder(id, "/new".into()));
            assert!(matches!(poll_pinned(&mut save), std::task::Poll::Pending));
            handles[0].entered.recv().unwrap();
            assert_eq!(store.rows()[0].folder.as_deref(), Some("/old"));
            assert!(!shells.folder_confirmed(id, Some("/new")));
            assert!(!shells.folder_confirmed(id, Some("/old")));

            handles[0].release.send(()).unwrap();
            assert_eq!(drive_pinned(&mut save), ok);
            assert_eq!(shells.folder_confirmed(id, Some("/new")), ok);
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
            shells.end_later(id, &saved.id, false).await;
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
                shells.end_later(id, &saved.id, false).await;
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
                if socket.is_none() && !present {
                    // Without a folder, a socket or the session itself, nothing
                    // proves that it is over: the close stays pending.
                    tokio::time::sleep(Duration::from_secs(200)).await;
                    assert_eq!(store.ending(), Some(true));
                    continue;
                }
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
        assert!(shells.mark_ending(id, false).await);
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
