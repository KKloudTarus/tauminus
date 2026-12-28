// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Session holders on a host reached over SSH (ADR 0053). The helper that
//! was installed there starts them, lists them and clears what they leave.
//! Each session the app shows has a channel of its own to its holder's
//! socket; a server that connects to no sockets runs the helper in between.
//!
//! A link that is down says nothing about a session. It is over only when the
//! helper on the host says so.

mod shells;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use tauminus_domain::SessionId;
use tauminus_domain::hold::{HeldId, Launch, Launched, NOTHING_RUNS, Nonce, STILL_ENDING, TOLD};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::time::timeout;
use tracing::debug;

use crate::held::{DialError, Dialled, Duplex, HolderDial};
use crate::ports::{BoxFuture, KeptSession, KeptState, Orphan, SocketError, SshConnection};

/// How long the helper may take for one thing.
const ANSWER: Duration = Duration::from_secs(15);
const MAX_LINE: u64 = 64 * 1024;
/// A host cannot fill memory: far more than any real list.
const MAX_LIST: u64 = 64 * 1024 * 1024;
/// How long a session waits for its host: until its tab is closed.
const PATIENCE: Duration = Duration::from_hours(30 * 24);
/// Printed after a list that is whole.
const WHOLE: &str = "tauminus-list-is-whole";
/// Follows what a command printed that failed. With neither the answer was cut
/// off.
const FAILED: &str = "tauminus-it-failed";

pub use shells::{
    HostAgent, HostLinks, HostSession, HostSessionStore, HostShells, NewNonce, NoHelper, NotKept,
    SessionSecret,
};

/// The host as it can be reached now.
pub struct Reached {
    /// Open, and authorized by the user before.
    pub connection: Arc<dyn SshConnection>,
    /// The absolute path of the helper, checked, of plain characters only.
    pub helper: String,
}

impl std::fmt::Debug for Reached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reached")
            .field("helper", &self.helper)
            .finish_non_exhaustive()
    }
}

/// The way to one host. It never signs in and never asks the user.
pub trait HostWay: Send + Sync + 'static {
    /// A connection that is open, and authorized by the user before.
    fn link(&self) -> BoxFuture<'_, Result<Arc<dyn SshConnection>, String>>;

    /// The same with the helper there.
    fn helper(&self) -> BoxFuture<'_, Result<Reached, String>>;

    /// Bytes nobody can guess, new at every call.
    fn nonce(&self) -> io::Result<Nonce>;
}

/// A holder that listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub process: u32,
    pub socket: String,
}

/// The holders of one account on one host.
#[derive(Clone)]
pub struct HostHolders {
    way: Arc<dyn HostWay>,
}

impl std::fmt::Debug for HostHolders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostHolders").finish_non_exhaustive()
    }
}

impl HostHolders {
    pub fn new(way: Arc<dyn HostWay>) -> Self {
        Self { way }
    }

    async fn run(&self, args: &str) -> Result<Box<dyn Duplex>, String> {
        let Reached { connection, helper } = self.way.helper().await?;
        let command = format!("{helper} {args}");
        let pipe = connection.open_pipe(&command).await;
        pipe.map_err(|error| error.to_string())
    }

    /// Starts a holder. Its program runs once somebody attaches.
    ///
    /// # Errors
    /// Why there is none. It may still have started when the link broke; it
    /// ends by itself then, with nothing run.
    pub async fn start(&self, launch: &Launch) -> Result<Waiting, String> {
        let work = async {
            let mut pipe = self.run("hold").await?;
            let bytes = zeroize::Zeroizing::new(launch.encode());
            let broken = |error: io::Error| format!("the helper did not answer: {error}");
            pipe.write_all(&bytes).await.map_err(broken)?;
            pipe.flush().await.map_err(broken)?;
            let len = pipe.read_u32().await.map_err(broken)?;
            let len = usize::try_from(len).unwrap_or(usize::MAX);
            if len > Launched::MAX {
                return Err("the helper gave an answer this version does not know".into());
            }
            let mut fields = vec![0; len];
            pipe.read_exact(&mut fields).await.map_err(broken)?;
            match Launched::decode(&fields) {
                Ok(Launched::Ready { pid, socket }) => Ok(Waiting {
                    process: pid,
                    socket: String::from_utf8(socket)
                        .map_err(|_| "the socket's path is not text".to_owned())?,
                }),
                Ok(Launched::Refused(why)) => Err(why),
                Err(_) => Err("the helper gave an answer this version does not know".into()),
            }
        };
        timeout(ANSWER, work)
            .await
            .map_err(|_| "the helper did not answer".to_owned())?
    }

    async fn listed(&self) -> Result<Listing, String> {
        let work = async {
            let pipe = self.run(&format!("hold-list && echo {WHOLE}")).await?;
            read_list(pipe).await
        };
        timeout(ANSWER, work)
            .await
            .map_err(|_| "the helper did not answer".to_owned())?
    }

    /// The sessions kept on the host.
    ///
    /// # Errors
    /// Why nobody can tell.
    pub async fn list(&self) -> Result<Vec<KeptSession>, String> {
        Ok(begun(self.listed().await?.all))
    }

    /// Drops what is left of one that is over. The helper refuses while its
    /// holder may live, or its program, unless the user was `told` of that.
    pub async fn forget(&self, id: HeldId, told: bool) {
        let work = async {
            if told && self.did(&format!("hold-forget {TOLD} {id}")).await?.0 {
                return Ok(true);
            }
            // An older helper does not know the option.
            Ok::<_, String>(self.did(&format!("hold-forget {id}")).await?.0)
        };
        let why = match timeout(ANSWER, work).await {
            Ok(Ok(true)) => return,
            Ok(Ok(false)) => "the helper refused".to_owned(),
            Ok(Err(why)) => why,
            Err(_) => "the helper did not answer".to_owned(),
        };
        debug!(%id, why, "a session's record stays on its host");
    }

    /// Whether the helper did it, and what it printed. An error when nobody can
    /// tell.
    async fn did(&self, args: &str) -> Result<(bool, String), String> {
        let command = format!("{args} && echo {WHOLE} || echo {FAILED}");
        let pipe = self.run(&command).await?;
        let mut said = Vec::new();
        let read = pipe.take(1024 * 1024).read_to_end(&mut said).await;
        read.map_err(|error| error.to_string())?;
        let said = String::from_utf8_lossy(&said).into_owned();
        let done = said.contains(WHOLE);
        if !done && !said.contains(FAILED) {
            return Err("the answer of the helper was cut off".into());
        }
        Ok((done, said))
    }

    /// Ends the session's program, and its holder with it. An error when the
    /// helper did not say what came of it.
    async fn stop(&self, id: HeldId) -> Result<Stopped, String> {
        let work = async {
            let (done, said) = self.did(&format!("hold-stop {id}")).await?;
            Ok(if done || nothing_runs(&said) {
                Stopped::Over
            } else if says(&said, STILL_ENDING) {
                Stopped::Ending
            } else {
                Stopped::Refused
            })
        };
        timeout(ANSWER, work)
            .await
            .map_err(|_| "the helper did not answer".to_owned())?
    }

    /// The way to one holder. `socket` is where it listens, when known.
    pub fn dial(&self, id: HeldId, socket: Option<String>) -> Arc<HostDial> {
        Arc::new(HostDial {
            holders: self.clone(),
            id,
            socket: Mutex::new(socket),
            joined: AtomicBool::new(false),
            explained: AtomicBool::new(false),
        })
    }
}

/// What came of a stop, as the helper said it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stopped {
    /// Nothing of the session runs.
    Over,
    /// It was asked to end, and takes its time.
    Ending,
    /// The helper cannot end it. An older one also says this of a holder that
    /// takes its time.
    Refused,
}

/// Reaches one holder on a host.
pub struct HostDial {
    holders: HostHolders,
    id: HeldId,
    socket: Mutex<Option<String>>,
    /// The server connects to no sockets, so the helper stands in between.
    joined: AtomicBool,
    /// See [`HolderDial::explained`].
    explained: AtomicBool,
}

impl std::fmt::Debug for HostDial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostDial")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl HostDial {
    fn id(&self) -> HeldId {
        self.id
    }

    fn known(&self) -> Option<String> {
        let socket = self.socket.lock();
        socket.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// `None` when the server did not connect to it.
    async fn direct(&self, socket: &str) -> Result<Option<Box<dyn Duplex>>, DialError> {
        let connection = self.holders.way.link().await.map_err(down)?;
        match connection.open_socket(socket).await {
            Ok(stream) => Ok(Some(stream)),
            Err(SocketError::Refused) => Ok(None),
            Err(error) => Err(down(error.to_string())),
        }
    }

    async fn connect(&self) -> Result<Box<dyn Duplex>, DialError> {
        let known = self.known();
        if !self.joined.load(Ordering::Relaxed)
            && let Some(socket) = &known
            && let Some(stream) = self.direct(socket).await?
        {
            return Ok(stream);
        }
        // Nobody listens there, or the server does not connect to sockets.
        // Only the helper can tell.
        let list = self.holders.listed().await.map_err(down)?;
        // Without a socket nobody can tell whether it was this folder.
        let whole = !list.more && known.is_some();
        let here = list.look_up(self.id, known.as_deref()).map_err(down)?;
        let explained = match here.as_ref().map(|here| &here.session.state) {
            None => whole,
            Some(KeptState::Ended { .. } | KeptState::Lost { restarted: true }) => true,
            Some(_) => false,
        };
        self.explained.store(explained, Ordering::Relaxed);
        let Some(here) = here else {
            return Err(DialError::Gone);
        };
        let moved = here.socket.is_some() && here.socket != known;
        if moved {
            // Also of one that is gone: what is left of it is asked for next.
            (*self.socket.lock().unwrap_or_else(PoisonError::into_inner)).clone_from(&here.socket);
        }
        match here.session.state {
            KeptState::Here | KeptState::Unreachable => {}
            KeptState::Ended { .. } | KeptState::Lost { .. } | KeptState::Orphaned { .. } => {
                return Err(DialError::Gone);
            }
        }
        if moved {
            self.joined.store(false, Ordering::Relaxed);
            if let Some(socket) = &here.socket
                && let Some(stream) = self.direct(socket).await?
            {
                return Ok(stream);
            }
        }
        if !self.joined.swap(true, Ordering::Relaxed) {
            debug!(id = %self.id, "the server connects to no sockets; the helper does");
        }
        let joined = self.holders.run(&format!("hold-connect {}", self.id)).await;
        joined.map_err(down)
    }
}

fn down(why: String) -> DialError {
    DialError::Io(io::Error::new(io::ErrorKind::NotConnected, why))
}

fn session(id: HeldId) -> SessionId {
    SessionId::new(u128::from_be_bytes(*id.as_bytes()))
}

impl HolderDial for HostDial {
    fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
        Box::pin(async move {
            // Nobody can check a process of another machine.
            Ok(Dialled {
                stream: self.connect().await?,
                process: 0,
            })
        })
    }

    fn patience(&self) -> Duration {
        PATIENCE
    }

    fn shared(&self) -> bool {
        true
    }

    fn nonce(&self) -> Result<Nonce, DialError> {
        Ok(self.holders.way.nonce()?)
    }

    fn clear(&self, told: bool) -> BoxFuture<'_, ()> {
        Box::pin(self.holders.forget(self.id, told))
    }

    fn explained(&self) -> bool {
        self.explained.load(Ordering::Relaxed)
    }

    fn orphan(&self) -> BoxFuture<'_, Result<Option<Orphan>, String>> {
        Box::pin(async move {
            let list = self.holders.listed().await?;
            list.orphan(self.id, self.known().as_deref())
        })
    }
}

async fn read_list(pipe: impl tokio::io::AsyncRead + Unpin) -> Result<Listing, String> {
    let mut reader = tokio::io::BufReader::new(pipe.take(MAX_LIST));
    let mut list = Listing::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = (&mut reader)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|error| format!("the list broke off: {error}"))?;
        if n == 0 {
            return Err("the list is not whole".into());
        }
        if n as u64 > MAX_LINE {
            return Err("a line of the list is too long".into());
        }
        let text = String::from_utf8_lossy(&line);
        if text.trim_end() == WHOLE {
            return Ok(list);
        }
        list.push(&text);
    }
}

/// What a host says of its sessions.
#[derive(Default)]
struct Listing {
    /// Where it looked, and whether that is there. An older helper does not
    /// say.
    place: Option<(String, bool)>,
    /// Whether no program of a lost session goes on. The first helpers say
    /// that a session is lost also when they could not tell.
    lost_is_over: bool,
    all: Vec<Listed>,
    /// It leaves some out.
    more: bool,
}

impl Listing {
    /// See [`orphan`]. The session listened at `socket`.
    fn orphan(self, id: HeldId, socket: Option<&str>) -> Result<Option<Orphan>, String> {
        let more = self.more;
        match self.look_up(id, socket)?.map(|one| one.session.state) {
            // It leaves out only sessions without a holder.
            None if more => Ok(Some(Orphan { pid: None })),
            Some(KeptState::Unreachable) => Err("its holder does not answer".into()),
            Some(KeptState::Orphaned { pid }) => Ok(Some(Orphan { pid })),
            _ => Ok(None),
        }
    }

    /// The session that listened at `socket`, `None` when nothing is left of
    /// it. An error when the host does not have its folder: another machine
    /// has the host's name now, or its home folder is not there. Then it may
    /// run where it was.
    fn look_up(self, id: HeldId, socket: Option<&str>) -> Result<Option<Listed>, String> {
        let elsewhere = !self.covers(socket);
        let found = self.find(id);
        if found.is_none() && elsewhere {
            return Err("the host does not have this session's folder".into());
        }
        Ok(found)
    }

    /// Whether a session that listened at `socket` would be in it.
    fn covers(&self, socket: Option<&str>) -> bool {
        if self.place.as_ref().is_some_and(|(_, missing)| *missing) {
            return false;
        }
        let (Some((folder, missing)), Some(socket)) = (&self.place, socket) else {
            return true;
        };
        let parent = socket.rsplit_once('/').map(|(parent, _)| parent);
        !missing && parent == Some(folder.trim_end_matches('/'))
    }

    fn find(self, id: HeldId) -> Option<Listed> {
        let mut all = self.all.into_iter();
        all.find(|one| one.session.id == session(id))
    }
}

struct Listed {
    session: KeptSession,
    /// Its program runs once somebody attaches.
    waiting: bool,
    socket: Option<String>,
}

#[derive(Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the fields of the helper's JSON lines"
)]
struct Line {
    folder: Option<String>,
    #[serde(default)]
    missing: bool,
    #[serde(default)]
    lost_is_over: bool,
    #[serde(default)]
    more: bool,
    id: Option<String>,
    state: Option<String>,
    #[serde(default)]
    restarted: bool,
    socket: Option<String>,
    record: Option<Record>,
}

#[derive(Deserialize)]
struct Record {
    exit: Option<Ending>,
    pid: Option<u32>,
}

#[derive(Deserialize)]
struct Ending {
    code: Option<i32>,
}

/// Reads what `hold-list` prints. A line this version does not know is left
/// out.
#[must_use]
pub fn kept_sessions(text: &str) -> Vec<KeptSession> {
    begun(listed(text).all)
}

/// The program of session `id` that goes on although its holder is gone, from
/// what `hold-list` printed.
///
/// # Errors
/// The reason, when its holder may still run.
pub fn orphan(text: &str, id: HeldId) -> Result<Option<Orphan>, String> {
    listed(text).orphan(id, None)
}

/// Whether `hold-stop` found nothing to stop, from what it printed. It fails
/// then, as it does when something may still run.
#[must_use]
pub fn nothing_runs(said: &str) -> bool {
    says(said, NOTHING_RUNS)
}

fn says(said: &str, what: &str) -> bool {
    said.lines().any(|line| line.trim_end() == what)
}

/// Without those whose program never ran: the app that started them died.
fn begun(all: Vec<Listed>) -> Vec<KeptSession> {
    let begun = all.into_iter().filter(|one| !one.waiting);
    begun.map(|one| one.session).collect()
}

fn listed(text: &str) -> Listing {
    let mut list = Listing::default();
    for line in text.lines() {
        list.push(line);
    }
    list
}

impl Listing {
    fn push(&mut self, text: &str) {
        let Ok(line) = serde_json::from_str::<Line>(text) else {
            return;
        };
        if let Some(folder) = line.folder {
            self.place = Some((folder, line.missing));
            self.lost_is_over = line.lost_is_over;
            return;
        }
        self.more |= line.more;
        let (Some(id), Some(word)) = (line.id.and_then(|id| id.parse::<HeldId>().ok()), line.state)
        else {
            return;
        };
        let pid = line.record.as_ref().and_then(|record| record.pid);
        let exit = line.record.and_then(|record| record.exit);
        let code = exit.and_then(|exit| exit.code).map(i32::cast_unsigned);
        let state = match word.as_str() {
            "waiting" | "running" | "exited" => KeptState::Here,
            "ended" => KeptState::Ended { code },
            "orphaned" => KeptState::Orphaned { pid },
            // Its record may be broken, or its program another user's.
            "lost" if !self.lost_is_over && !line.restarted => KeptState::Orphaned { pid: None },
            "lost" => KeptState::Lost {
                restarted: line.restarted,
            },
            _ => KeptState::Unreachable,
        };
        self.all.push(Listed {
            session: KeptSession {
                id: session(id),
                state,
            },
            waiting: word == "waiting",
            socket: line.socket,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_nobody_can_name_is_not_taken_for_none() {
        let id = "00000000000000000000000000000001";
        let of = |state: &str, pid: &str| {
            let record = format!(
                r#"{{"holder":7,"started":1,"boot":"b","version":"0.0.7","full_access":false{pid}}}"#
            );
            let line = format!(r#"{{"id":"{id}","state":"{state}","record":{record}}}"#);
            let first = orphan(&line, id.parse().unwrap());
            let place = r#"{"folder":"/h","missing":false,"lost_is_over":true}"#;
            let now = orphan(&format!("{place}\n{line}"), id.parse().unwrap());
            [first, now]
        };
        let program = |pid| Ok(Some(Orphan { pid }));
        let both = |one: Result<_, String>| [one.clone(), one];
        assert_eq!(of("orphaned", r#","pid":42"#), both(program(Some(42))));
        assert_eq!(of("orphaned", ""), both(program(None)));
        // The first helpers say this also when they could not tell.
        assert_eq!(of("lost", r#","pid":42"#), [program(None), Ok(None)]);
        assert_eq!(of("ended", r#","pid":42"#), both(Ok(None)));
        let missing = |text| orphan(text, id.parse().unwrap());
        assert_eq!(missing(""), Ok(None));
        assert_eq!(missing(r#"{"more":true}"#), program(None));
        let unreachable = of("unreachable", r#","pid":42"#);
        assert!(unreachable.iter().all(Result::is_err));
    }

    /// The session may run where it was. One that is in the list is there.
    #[test]
    fn a_folder_that_is_not_there_says_nothing_of_its_sessions() {
        let name = "00000000000000000000000000000001";
        let id = name.parse().unwrap();
        let row = format!("\n{{\"id\":\"{name}\",\"state\":\"orphaned\",\"record\":null}}");
        let socket = format!("/h/{name}.sock");
        for (folder, missing, there) in [
            ("/h", false, true),
            ("/h/", false, true),
            ("/h", true, false),
            ("/other", false, false),
        ] {
            let what = format!("{folder}, {missing}");
            let place = format!(r#"{{"folder":"{folder}","missing":{missing}}}"#);
            let without = || listed(&place);
            let with = || listed(&format!("{place}{row}"));
            assert_eq!(without().covers(None), !missing, "{what}, unknown socket");
            let found = without().look_up(id, Some(&socket));
            assert_eq!(found.map(|one| one.is_some()).ok(), there.then_some(false));
            let left = without().orphan(id, Some(&socket));
            assert_eq!(left.ok(), there.then_some(None), "{what}");
            assert!(with().look_up(id, Some(&socket)).unwrap().is_some());
            let left = with().orphan(id, Some(&socket));
            assert_eq!(left, Ok(Some(Orphan { pid: None })), "{what}");
        }
    }

    #[tokio::test]
    async fn long_lists_need_a_marker_and_bounded_lines() {
        let row =
            r#"{"id":"00000000000000000000000000000001","state":"running","restarted":false}"#;
        let mut text = format!("{row}\n").repeat(15000);
        assert!(text.len() > 1024 * 1024);
        assert!(read_list(text.as_bytes()).await.is_err());
        text.push_str(WHOLE);
        assert_eq!(read_list(text.as_bytes()).await.unwrap().all.len(), 15000);
        let long = format!("{}\n{WHOLE}", "x".repeat(65537));
        assert!(read_list(long.as_bytes()).await.is_err());
    }

    /// What `hold-list` of the first release prints. An app reads it from hosts
    /// for as long as a helper of that release is there.
    #[test]
    fn a_list_of_the_first_release_is_still_read() {
        let id = |n: u8| format!("{n:032x}");
        let record = r#""holder":7,"started":1700000000000,"boot":"b","version":"0.0.7","full_access":false"#;
        let entry = |n, state: &str, restarted, more: &str| {
            let id = id(n);
            format!(
                r#"{{"id":"{id}","state":"{state}","restarted":{restarted},"socket":"/h/{id}.sock","record":{{{record}{more}}}}}"#
            )
        };
        let text = [
            r#"{"folder":"/h","missing":false}"#.to_owned(),
            entry(1, "waiting", false, ""),
            entry(2, "running", false, r#","pid":42"#),
            entry(3, "exited", false, ""),
            entry(
                4,
                "ended",
                false,
                r#","exit":{"code":3,"signal":null,"at":5}"#,
            ),
            entry(5, "lost", true, ""),
            entry(6, "orphaned", false, r#","pid":42"#),
            entry(7, "unreachable", false, ""),
            // A state of a newer release: it may run.
            entry(8, "resting", false, ""),
            // It says so also when it could not tell.
            entry(9, "lost", false, r#","pid":42"#),
            r#"{"more":true}"#.to_owned(),
        ]
        .join("\n");
        let states: Vec<_> = kept_sessions(&text)
            .into_iter()
            .map(|one| (one.id.get(), one.state))
            .collect();
        assert_eq!(
            states,
            [
                (2, KeptState::Here),
                (3, KeptState::Here),
                (4, KeptState::Ended { code: Some(3) }),
                (5, KeptState::Lost { restarted: true }),
                (6, KeptState::Orphaned { pid: Some(42) }),
                (7, KeptState::Unreachable),
                (8, KeptState::Unreachable),
                (9, KeptState::Orphaned { pid: None }),
            ]
        );
        assert_eq!(listed(&text).place, Some(("/h".to_owned(), false)));
    }
}
