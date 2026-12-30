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

use super::{HostDial, HostHolders, HostWay, Reached};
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
    /// One write at a time, so that the disk ends with what is known last.
    writing: Arc<tokio::sync::Mutex<()>>,
    /// Folders learned in memory whose write did not reach the disk.
    unsaved_folders: Mutex<HashSet<HeldId>>,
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
            writing: Arc::default(),
            unsaved_folders: Mutex::default(),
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
        let mut record = HostSession::new(id, host, note);
        let mut opening = Opening {
            shells: self,
            id,
            host: &host.id,
            over: false,
        };
        if let Err(why) = self.save(record.clone()).await {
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
        record.socket = Some(waiting.socket);
        if let Err(why) = self.save(record.clone()).await {
            debug!(%id, why, "the socket of a session is asked for again later");
        }
        let dial = self.dial(&holders, id, record.socket, record.folder);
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
                    sessions.keep_ended(slot, meta, words, end);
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
        })
    }

    async fn remember_folder(&self, id: HeldId, folder: String) -> bool {
        let name = id.to_string();
        {
            let mut known = self.known();
            let Some(record) = known.iter_mut().find(|one| one.id == name) else {
                return true;
            };
            let unsaved = self
                .0
                .unsaved_folders
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&id);
            if record.folder.as_ref() == Some(&folder) && record.folder_confirmed && !unsaved {
                return true;
            }
            record.folder = Some(folder);
            record.folder_confirmed = true;
        }
        if let Err(why) = self.write(name).await {
            self.0
                .unsaved_folders
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id);
            warn!(%id, why, "a session's folder is not written down");
            false
        } else {
            self.0
                .unsaved_folders
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            true
        }
    }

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

    /// Saves an observed folder without claiming it can prove absence alone.
    fn folder_unknown(&self, id: HeldId) -> bool {
        let name = id.to_string();
        let known = self.known();
        known
            .iter()
            .find(|one| one.id == name)
            .is_some_and(|one| one.folder.is_none())
    }

    async fn remember_folder_unconfirmed(&self, id: HeldId, folder: String) -> bool {
        let name = id.to_string();
        {
            let mut known = self.known();
            let Some(record) = known.iter_mut().find(|one| one.id == name) else {
                return true;
            };
            let unsaved = self
                .0
                .unsaved_folders
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&id);
            if record.folder.as_ref() == Some(&folder) && !record.folder_confirmed && !unsaved {
                return true;
            }
            record.folder = Some(folder);
            record.folder_confirmed = false;
        }
        if let Err(why) = self.write(name).await {
            self.0
                .unsaved_folders
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id);
            warn!(%id, why, "a session's folder is not written down");
            false
        } else {
            self.0
                .unsaved_folders
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            true
        }
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Vec<HostSession>> {
        self.0.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn save(&self, record: HostSession) -> Result<(), String> {
        let name = record.id.clone();
        {
            let mut known = self.known();
            known.retain(|one| one.id != name);
            known.push(record);
        }
        self.write(name).await
    }

    /// Writes down what is known of a session now, unless it was removed.
    async fn write(&self, name: String) -> Result<(), String> {
        let turn = Arc::clone(&self.0.writing).lock_owned().await;
        let record = self.known().iter().find(|one| one.id == name).cloned();
        let Some(record) = record else { return Ok(()) };
        let store = Arc::clone(&self.0.store);
        let saved = blocking(move || {
            let _turn = turn;
            store.save(&record)
        })
        .await?;
        saved.map_err(|error| format!("the session could not be written down: {error}"))
    }

    async fn forget(&self, id: HeldId) {
        if let Err(why) = self.remove(id).await {
            warn!(%id, why, "a session's record stays");
        }
    }

    async fn remove(&self, id: HeldId) -> Result<(), String> {
        let name = id.to_string();
        self.known().retain(|one| one.id != name);
        let turn = Arc::clone(&self.0.writing).lock_owned().await;
        let store = Arc::clone(&self.0.store);
        let removed = blocking(move || {
            let _turn = turn;
            store.remove(&name)
        })
        .await?;
        removed.map_err(|error| format!("the session's record stays: {error}"))
    }

    /// Writes down that the session is to end, so that a later run of the app
    /// sees to it if this one cannot. False when nothing is known of it.
    async fn mark_ending(&self, id: HeldId, automatic: bool) -> bool {
        let name = id.to_string();
        let (changed, previous) = {
            let mut known = self.known();
            let Some(record) = known.iter_mut().find(|one| one.id == name) else {
                return false;
            };
            let previous = (record.ending, record.automatic, record.folder_confirmed);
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
            if changed {
                record.folder_confirmed = false;
            }
            (changed, previous)
        };
        if changed && let Err(why) = self.write(name.clone()).await {
            warn!(%id, why, "a session is only ended while this app runs");
            if let Some(record) = self.known().iter_mut().find(|one| one.id == name) {
                (record.ending, record.automatic, record.folder_confirmed) = previous;
            }
            return false;
        }
        true
    }

    /// A retained warning leaves its saved row not marked as ending. Only an
    /// automatic mark is cleared: an explicit close must survive this.
    async fn clear_ending(&self, id: HeldId) -> bool {
        let name = id.to_string();
        {
            let mut known = self.known();
            let Some(record) = known.iter_mut().find(|one| one.id == name) else {
                return false;
            };
            if !record.automatic {
                return false;
            }
            record.ending = false;
            record.automatic = false;
        }
        if let Err(why) = self.write(name).await {
            warn!(%id, why, "a session's ending mark is not written down");
        }
        true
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
                        debug!(%id, why, "a session on a removed host is not ended yet");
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
    let mut wait = SOONEST;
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
            Ok(EndResult::Ended) => break,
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
            Err(why) => debug!(%id, why, "a session on a host is not ended yet"),
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LATEST);
        let known = shells.upgrade().map(HostShells);
        if !known.is_some_and(|shells| shells.known().iter().any(|one| one.id == name)) {
            ending_done(&shells, id);
            return;
        }
    }
    info!(%id, "ended a session on a host that was away");
    if let Some(shells) = shells.upgrade() {
        HostShells(shells).forget(id).await;
    }
    ending_done(&shells, id);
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
    let _ = end_attempt_with(shells, holders, id, socket, folder, false).await?;
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "one close attempt checks folder authority before and after remote effects"
)]
async fn end_attempt_with(
    shells: &Weak<Shared>,
    holders: &HostHolders,
    id: HeldId,
    socket: Option<&str>,
    folder: &mut Option<String>,
    automatic: bool,
) -> Result<EndResult, String> {
    let list = holders.listed().await?;
    let elsewhere =
        !list.covers_with(socket, folder.as_deref()) || !list.covers_folder(folder.as_deref());
    let seen = (list.place.as_ref())
        .filter(|(_, missing)| !missing)
        .map(|(folder, _)| folder.clone());
    let first = list.find(id);
    let mut confirmed = shells
        .upgrade()
        .is_some_and(|shells| HostShells(shells).folder_confirmed(id, folder.as_deref()));
    let mut observed = false;
    // Only a list that has the session tells which folder is its own.
    if first.is_some()
        && let Some(seen) = seen
    {
        *folder = Some(seen.clone());
        observed = true;
        let saved = if let Some(shells) = shells.upgrade() {
            HostShells(shells)
                .remember_folder_unconfirmed(id, seen)
                .await
        } else {
            false
        };
        if !saved {
            return Err("the session's folder is not written down".into());
        }
        confirmed = false;
    }
    if first.is_none() && elsewhere {
        return Err("the host does not have its folder".into());
    }
    let unknown = shells
        .upgrade()
        .is_some_and(|shells| HostShells(shells).folder_unknown(id));
    if first.is_none() && folder.is_some() && !confirmed && !unknown {
        return Err("the host's folder is not confirmed".into());
    }
    if first.as_ref().is_some_and(|one| one.waiting) {
        // What starts its program may still be on its way. If nothing
        // comes it ends by itself, and a later list of its folder says so.
        confirm_folder(shells, id, folder.as_deref()).await;
        return Err("nothing runs in it yet".into());
    }
    let state = first.map(|one| one.session.state);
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
    match state {
        None => return Ok(EndResult::Ended),
        Some(
            KeptState::Here
            | KeptState::Unreachable
            | KeptState::Unreadable
            | KeptState::Orphaned { .. },
        ) => {
            if let Err(why) = holders.stop(id).await {
                confirm_folder(shells, id, folder.as_deref()).await;
                return Err(why);
            }
        }
        Some(KeptState::Ended { .. } | KeptState::Lost { .. }) => {}
    }
    holders.forget(id).await;
    let listed = match holders.listed().await {
        Ok(listed) => listed,
        Err(why) => {
            // It is over by now, and nothing showed it in another folder.
            confirm_folder(shells, id, folder.as_deref()).await;
            return Err(why);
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
        let saved = if let Some(shells) = shells.upgrade() {
            HostShells(shells).remember_folder(id, seen).await
        } else {
            false
        };
        if !saved {
            return Err("the session's folder is not written down".into());
        }
        confirmed = true;
    }
    if !listed.covers_with(socket, folder.as_deref()) || !listed.covers_folder(folder.as_deref()) {
        // A different folder says nothing about the folder just observed.
        if observed {
            confirm_folder(shells, id, folder.as_deref()).await;
        }
        return Err("the host does not have its folder".into());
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
        return Err("it still runs".into());
    }
    if folder.is_some() && !confirmed && !observed && !unknown {
        return Err("the host's folder is not confirmed".into());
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
        Box::pin(async move {
            let result = self.dial.dial().await;
            if let Some(folder) = self.dial.identified_folder()
                && let Some(shells) = self.shells()
            {
                shells.remember_folder(self.dial.id(), folder).await;
            }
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

    fn clear(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.dial.clear().await;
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
            let found = self.dial.orphan().await;
            if let Some(folder) = self.dial.identified_folder()
                && let Some(shells) = self.shells()
            {
                shells.remember_folder(self.dial.id(), folder).await;
            }
            found
        })
    }

    fn known_orphan(&self) -> Result<Option<u32>, String> {
        self.dial.known_orphan()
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
    use tokio::io::AsyncWriteExt as _;

    struct ScriptedHost {
        replies: Mutex<std::collections::VecDeque<(&'static str, String)>>,
        gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
        asked: Option<Arc<tokio::sync::Notify>>,
    }

    impl ScriptedHost {
        fn new(replies: Vec<(&'static str, String)>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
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
                replies: Mutex::new(replies.into()),
                gate: Mutex::new(Some(gate)),
                asked: Some(asked),
            }
        }
    }

    impl SshConnection for ScriptedHost {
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
            if let Some(asked) = &self.asked {
                asked.notify_one();
            }
            let gate = self.gate.lock().unwrap().take();
            Box::pin(async move {
                let (reader, mut writer) = tokio::io::duplex(4096);
                tokio::spawn(async move {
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

    #[tokio::test]
    async fn an_automatic_restore_keeps_an_orphan_warning_and_clears_ending() {
        let id = HeldId::from_bytes([11; 16]);
        let rows = Arc::new(Rows::default());
        rows.save(&saved_row(id, true, true)).unwrap();
        let folder = r#"{"folder":"/saved","missing":false}"#;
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
        let folder = r#"{"folder":"/saved","missing":false}"#;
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
        let folder = r#"{"folder":"/saved","missing":false}"#;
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
        let folder = r#"{"folder":"/saved","missing":false}"#;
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
        let elsewhere = r#"{"folder":"/elsewhere","missing":false}"#;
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
        let saved = r#"{"folder":"/saved","missing":false}"#;
        let present = format!("{saved}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let elsewhere = r#"{"folder":"/elsewhere","missing":false}"#;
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
        let folder = r#"{"folder":"/saved","missing":false}"#;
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
            let elsewhere = r#"{"folder":"/elsewhere","missing":false}"#;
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
                whole(r#"{"folder":"/saved","missing":true}"#),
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
        let folder = r#"{"folder":"/saved","missing":false}"#;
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
        let folder = r#"{"folder":"/saved","missing":false}"#;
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

    /// Both leave the attempt after the session was seen in the folder, and
    /// its next list there no longer has it.
    #[tokio::test(start_paused = true)]
    async fn a_session_gone_after_an_unfinished_attempt_leaves_no_row() {
        let id = HeldId::from_bytes([27; 16]);
        let saved = r#"{"folder":"/saved","missing":false}"#;
        let seen = |state| {
            whole(&format!(
                "{saved}\n{{\"id\":\"{id}\",\"state\":\"{state}\"}}"
            ))
        };
        let given_up = vec![("hold-list", seen("waiting"))];
        let unanswered = vec![
            ("hold-list", seen("running")),
            ("hold-stop", whole("")),
            ("hold-forget", whole("")),
            ("hold-list", String::new()),
        ];
        for (what, mut replies) in [
            ("nothing ran in it yet", given_up),
            ("the last list failed", unanswered),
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
            let saved = r#"{"folder":"/saved","missing":false}"#;
            let new = r#"{"folder":"/new","missing":false}"#;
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
        let saved = r#"{"folder":"/saved","missing":false}"#;
        let new = r#"{"folder":"/new","missing":false}"#;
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
                let old = r#"{"folder":"/old","missing":false}"#;
                let new = r#"{"folder":"/new","missing":false}"#;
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
        let old = r#"{"folder":"/old","missing":false}"#;
        let new = r#"{"folder":"/new","missing":false}"#;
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
        store.fail.store(true, std::sync::atomic::Ordering::SeqCst);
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

    #[tokio::test(start_paused = true)]
    async fn a_failed_folder_write_before_remote_effects_dispatches_nothing() {
        let id = HeldId::from_bytes([25; 16]);
        let old = r#"{"folder":"/old","missing":false}"#;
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
        store.fail.store(true, std::sync::atomic::Ordering::SeqCst);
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
        let saved = r#"{"folder":"/saved","missing":false}"#;
        let new = r#"{"folder":"/new","missing":false}"#;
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
        store.fail.store(false, std::sync::atomic::Ordering::SeqCst);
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
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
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
            if self.fail.load(std::sync::atomic::Ordering::SeqCst)
                && row.folder.as_deref() == Some("/new")
            {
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

    #[tokio::test]
    async fn a_learned_folder_replaces_the_socket_parent_at_every_lookup() {
        let id = HeldId::from_bytes([15; 16]);
        let folder = r#"{"folder":"/new","missing":false}"#;
        let rows = Arc::new(Rows::default());
        let mut row = ending_row(id, false);
        row.socket = Some("/old/x.sock".into());
        row.folder = Some("/new".into());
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
        let folder = r#"{"folder":"/saved","missing":false}"#;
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
        store.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        shells.remember_folder(id, "/saved".into()).await;
        assert_eq!(rows.load().unwrap()[0].folder.as_deref(), Some("/saved"));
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

    /// Only a list that has the session tells which folder is its own.
    #[tokio::test(start_paused = true)]
    async fn a_pending_close_learns_no_folder_from_a_list_without_its_session() {
        let id = HeldId::from_bytes([4; 16]);
        let rows = Arc::new(Rows::default());
        let shells = shells_with(rows.clone(), &ending_row(id, true));
        let saved = r#"{"folder":"/saved","missing":false}"#;
        let present = format!("{saved}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        let holders = scripted(vec![
            (
                "hold-list",
                whole("{\"folder\":\"/elsewhere\",\"missing\":false}\n{\"more\":true}"),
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
        let folder = r#"{"folder":"/saved","missing":false}"#;
        let present = format!("{folder}\n{{\"id\":\"{id}\",\"state\":\"running\"}}");
        for socket in [None, Some(format!("/saved/{id}.sock"))] {
            for last in [false, true] {
                for absent in [
                    r#"{"folder":"/saved","missing":true}"#,
                    r#"{"folder":"/elsewhere","missing":false}"#,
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
                    let folder = rows.load().unwrap()[0].folder.clone();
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
}
