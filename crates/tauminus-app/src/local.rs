// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tauminus_domain::agent_call_wire::{ENDPOINT_VARIABLE, HELPER_VARIABLE, SESSION_VARIABLE};
use tauminus_domain::{LocalShell, SessionId, SessionMeta, TerminalSize};

use crate::agents::AgentSessions;
use crate::ports::{
    FoundShell, HeldNote, KeptSession, KeptShells, KeptState, OutputSink, PtyLauncher, ScreenModel,
    ShellFinder,
};
use crate::session::{SessionEnd, SessionError, SessionManager};

/// A shell asked for by path that is not one This computer offers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0} is not a shell found on this computer")]
pub struct UnknownShell(pub String);

/// What a local terminal is told so that `tauminus` works in it (#1187).
pub struct CallSetup {
    /// Where the app listens, when it can.
    pub endpoint: Option<String>,
    /// The verified helper, when this build has one. Blocks.
    pub helper: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Where a terminal starts that no folder is asked for.
    pub home: Option<String>,
}

impl std::fmt::Debug for CallSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallSetup").finish_non_exhaustive()
    }
}

/// Opens local shell sessions.
#[derive(Clone)]
pub struct LocalShells {
    launcher: Arc<dyn PtyLauncher>,
    sessions: Arc<SessionManager>,
    finder: Option<Arc<dyn ShellFinder>>,
    calls: Option<Arc<CallSetup>>,
    /// The folder each terminal of this run was started in.
    folders: Arc<Mutex<HashMap<SessionId, String>>>,
}

impl std::fmt::Debug for LocalShells {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalShells").finish_non_exhaustive()
    }
}

impl LocalShells {
    pub fn new(launcher: Arc<dyn PtyLauncher>, sessions: Arc<SessionManager>) -> Self {
        Self {
            launcher,
            sessions,
            finder: None,
            calls: None,
            folders: Arc::default(),
        }
    }

    /// Tells every terminal it starts what `tauminus` needs.
    #[must_use]
    pub fn with_calls(mut self, calls: CallSetup) -> Self {
        self.calls = Some(Arc::new(calls));
        self
    }

    /// The folder session `id` was started in, if this run of the app started
    /// it. Calls read their limits there, wherever the program went since.
    pub fn launch_folder(&self, id: SessionId) -> Option<String> {
        let folders = self.folders.lock().unwrap_or_else(PoisonError::into_inner);
        folders.get(&id).cloned()
    }

    /// `shell` with the variables that name session `id` and the app.
    fn told(&self, id: SessionId, shell: &LocalShell) -> LocalShell {
        let mut shell = shell.clone();
        let Some(calls) = &self.calls else {
            return shell;
        };
        let mut tell = |name: &str, value: String| shell.env.push((name.to_owned(), value));
        tell(SESSION_VARIABLE, id.hex());
        if let Some(endpoint) = &calls.endpoint {
            tell(ENDPOINT_VARIABLE, endpoint.clone());
        }
        if let Some(helper) = (calls.helper)() {
            tell(HELPER_VARIABLE, helper);
        }
        shell
    }

    fn remember(&self, id: SessionId, shell: &LocalShell) {
        let folder = match &shell.cwd {
            Some(cwd) => cwd.to_str().map(str::to_owned),
            None => self.calls.as_ref().and_then(|calls| calls.home.clone()),
        };
        if let Some(folder) = folder {
            let mut folders = self.folders.lock().unwrap_or_else(PoisonError::into_inner);
            folders.insert(id, folder);
        }
    }

    /// Offers the shells `finder` finds. Without one only the default shell
    /// starts, and [`shells`](Self::shells) is empty.
    #[must_use]
    pub fn with_finder(mut self, finder: Arc<dyn ShellFinder>) -> Self {
        self.finder = Some(finder);
        self
    }

    /// The shells a new terminal may start: the default first. Looks at the
    /// file system, so async callers run it on a blocking thread.
    pub fn shells(&self) -> Vec<FoundShell> {
        self.finder.as_ref().map(|f| f.shells()).unwrap_or_default()
    }

    /// `base` started with the shell at `path` instead of the default one,
    /// for one session only (spec 7.2-R4). `None` and the default shell's
    /// path leave `base` as it is. Only a shell [`shells`](Self::shells)
    /// lists is started: a path from the view is never run as given.
    ///
    /// # Errors
    /// [`UnknownShell`] when `path` is not a listed shell.
    pub fn with_shell(
        &self,
        base: LocalShell,
        path: Option<&str>,
    ) -> Result<LocalShell, UnknownShell> {
        let Some(path) = path else { return Ok(base) };
        let found = self
            .shells()
            .into_iter()
            .find(|shell| shell.path == path)
            .ok_or_else(|| UnknownShell(path.to_owned()))?;
        if found.default {
            return Ok(base);
        }
        Ok(LocalShell {
            program: Some(found.path),
            args: found.args,
            ..base
        })
    }

    /// Starts the executable and argv chosen by the native agent planner, as
    /// session `id`.
    pub fn launch_agent(
        &self,
        id: SessionId,
        process: &LocalShell,
        size: TerminalSize,
        note: &HeldNote,
    ) -> Result<crate::ports::TerminalStream, SessionError> {
        let stream = self
            .launcher
            .launch_kept(id, &self.told(id, process), size, note)
            .map_err(SessionError::Launch)?;
        self.remember(id, process);
        Ok(stream)
    }

    /// Where its sessions are.
    #[must_use]
    pub fn sessions(&self) -> &SessionManager {
        &self.sessions
    }

    /// Goes on with the shells from before this run of the app, and lists
    /// those that are over so their tabs can say how they ended. The agents
    /// among them are in `agents` again. Blocks, on a blocking thread of a tokio runtime.
    ///
    /// A session that cannot be reached is shown as such and never started
    /// again: it may still run. `false` when nothing could be listed, so that
    /// nobody takes that for no sessions.
    pub fn restore(
        &self,
        kept: &dyn KeptShells,
        agents: Option<(&Arc<AgentSessions>, &dyn ScreenModel)>,
    ) -> bool {
        let found = match kept.list() {
            Ok(found) => found,
            Err(why) => {
                tracing::warn!(%why, "the kept sessions could not be listed");
                return false;
            }
        };
        let (silent, here): (Vec<_>, Vec<_>) =
            (found.into_iter()).partition(|one| one.state == KeptState::Unreachable);
        for one in here {
            self.restore_one(kept, one, agents);
        }
        // Each is given its time to answer, and the window waits for the last.
        let runtime = tokio::runtime::Handle::current();
        std::thread::scope(|scope| {
            for one in silent {
                let runtime = &runtime;
                scope.spawn(move || {
                    let _runtime = runtime.enter();
                    self.restore_one(kept, one, agents);
                });
            }
        });
        true
    }

    fn restore_one(
        &self,
        kept: &dyn KeptShells,
        KeptSession { id, state }: KeptSession,
        agents: Option<(&Arc<AgentSessions>, &dyn ScreenModel)>,
    ) {
        let slot = match self.sessions.reserve_as(id) {
            Ok(slot) => slot,
            // A later look finds those that this run opened too.
            Err(SessionError::Here(_)) => return,
            Err(error) => {
                // It goes on, and the next start may have a place for it.
                tracing::warn!(%id, %error, "a kept session is not shown");
                return;
            }
        };
        let meta = SessionMeta::local();
        let orphan;
        let (words, code, lost) = match state {
            KeptState::Here | KeptState::Unreachable => match kept.attach(id) {
                Ok((note, size, stream)) => {
                    let meta = SessionMeta {
                        agent: note.agent.is_some(),
                        ..meta
                    };
                    let slot = slot.with_size(size);
                    let back = note.agent.as_ref().zip(agents);
                    let back = back.and_then(|(agent, (list, screens))| {
                        let back = list.returning(agent, &tauminus_domain::HostRef::Local);
                        let back = back.inspect_err(|error| {
                            tracing::warn!(%id, %error, "a kept agent is not in the list");
                        });
                        Some((back.ok()?, list, screens))
                    });
                    let follower = back.as_ref().map(|(one, ..)| Arc::clone(&one.follower));
                    self.sessions.attach_kept(slot, stream, meta, follower);
                    if let Some((one, list, screens)) = back {
                        list.returned(one, id, screens, size, &self.sessions);
                    }
                    return;
                }
                Err(why) => {
                    tracing::warn!(%id, %why, "a kept session could not be reached");
                    let words = "This session does not answer. It may still run.";
                    (words, None, true)
                }
            },
            KeptState::Ended { code } => {
                ("This session ended while Tauminus was closed.", code, false)
            }
            KeptState::Lost { restarted: true } => (
                "This session ended because the computer restarted.",
                None,
                true,
            ),
            KeptState::Orphaned { pid } => {
                orphan = crate::held::orphan_words(pid);
                (&*orphan, None, true)
            }
            KeptState::Lost { restarted: false } => (
                "This session was lost: the process that kept it is gone.",
                None,
                true,
            ),
        };
        self.sessions
            .keep_ended(slot, meta, words, SessionEnd { code, lost });
        if !matches!(state, KeptState::Here | KeptState::Unreachable) {
            kept.forget(id);
        }
    }

    /// Starts a local shell and streams its output to `sink` until it exits.
    ///
    /// Launching a process blocks for the length of a fork and exec, so async
    /// callers should run this on a blocking thread. Must run inside a tokio
    /// runtime, which blocking threads spawned by tokio are.
    pub fn open(
        &self,
        shell: &LocalShell,
        size: TerminalSize,
        sink: impl OutputSink,
    ) -> Result<SessionId, SessionError> {
        let slot = self.sessions.reserve()?;
        let told = self.told(slot.id(), shell);
        let stream = self
            .launcher
            .launch_kept(slot.id(), &told, size, &HeldNote::default())
            .map_err(SessionError::Launch)?;
        self.remember(slot.id(), shell);
        Ok(self
            .sessions
            .attach(slot.with_size(size), stream, sink, SessionMeta::local()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionConfig;

    struct Unused;

    impl PtyLauncher for Unused {
        fn launch(
            &self,
            _: &LocalShell,
            _: TerminalSize,
        ) -> Result<crate::ports::TerminalStream, crate::ports::LaunchError> {
            unreachable!("no shell is started")
        }
    }

    struct Found(Vec<FoundShell>);

    impl ShellFinder for Found {
        fn shells(&self) -> Vec<FoundShell> {
            self.0.clone()
        }
    }

    fn shell(path: &str, default: bool) -> FoundShell {
        FoundShell {
            path: path.to_owned(),
            name: path.rsplit('/').next().unwrap_or(path).to_owned(),
            default,
            args: vec!["-l".to_owned()],
        }
    }

    fn shells() -> LocalShells {
        LocalShells::new(
            Arc::new(Unused),
            Arc::new(SessionManager::new(SessionConfig::default())),
        )
        .with_finder(Arc::new(Found(vec![
            shell("/bin/zsh", true),
            shell("/bin/bash", false),
        ])))
    }

    fn in_folder() -> LocalShell {
        LocalShell {
            cwd: Some("/srv/api".into()),
            ..LocalShell::default()
        }
    }

    #[test]
    fn a_picked_shell_starts_in_the_same_folder_with_its_arguments() {
        let picked = shells().with_shell(in_folder(), Some("/bin/bash")).unwrap();
        assert_eq!(picked.program.as_deref(), Some("/bin/bash"));
        assert_eq!(picked.args, ["-l"]);
        assert_eq!(picked.cwd, in_folder().cwd);
    }

    #[test]
    fn no_pick_and_the_default_shell_start_as_before() {
        assert_eq!(shells().with_shell(in_folder(), None).unwrap(), in_folder());
        assert_eq!(
            shells().with_shell(in_folder(), Some("/bin/zsh")).unwrap(),
            in_folder()
        );
    }

    /// Keeps what each launch was given, and starts nothing.
    #[derive(Default)]
    struct Record(Mutex<Vec<LocalShell>>);

    impl PtyLauncher for Record {
        fn launch(
            &self,
            shell: &LocalShell,
            _: TerminalSize,
        ) -> Result<crate::ports::TerminalStream, crate::ports::LaunchError> {
            self.0.lock().unwrap().push(shell.clone());
            let (input, _) = tokio::sync::mpsc::channel(1);
            let (_, events) = tokio::sync::mpsc::channel(1);
            Ok(crate::ports::TerminalStream {
                input,
                events,
                terminator: Box::new(Ended),
            })
        }
    }

    struct Ended;

    impl crate::ports::Terminator for Ended {
        fn terminate(&self) {}
        fn kill(&self) {}
    }

    struct Silent;

    impl OutputSink for Silent {
        fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
            Ok(())
        }

        fn send_exit(&self, _: Option<u32>) {}
    }

    fn told_shells(
        endpoint: Option<&str>,
        helper: Option<&str>,
    ) -> (LocalShells, Arc<Record>, Arc<SessionManager>) {
        let record = Arc::new(Record::default());
        let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
        let helper = helper.map(str::to_owned);
        let shells = LocalShells::new(
            Arc::clone(&record) as Arc<dyn PtyLauncher>,
            Arc::clone(&sessions),
        )
        .with_calls(CallSetup {
            endpoint: endpoint.map(str::to_owned),
            helper: Arc::new(move || helper.clone()),
            home: Some("/home/me".into()),
        });
        (shells, record, sessions)
    }

    fn pairs(env: &[(&str, &str)]) -> Vec<(String, String)> {
        env.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[tokio::test]
    async fn every_terminal_is_told_its_session_the_endpoint_and_the_helper() {
        let (shells, record, sessions) = told_shells(Some("/run/a.sock"), Some("/bin/tauminus"));
        let size = TerminalSize::new(80, 24).unwrap();
        let shell = LocalShell {
            env: pairs(&[("OWN", "1"), ("TAUMINUS_SESSION", "old")]),
            ..in_folder()
        };
        let opened = shells.open(&shell, size, Silent).unwrap();
        let slot = sessions.reserve().unwrap();
        let agent = slot.id();
        shells
            .launch_agent(agent, &LocalShell::default(), size, &HeldNote::default())
            .unwrap();
        let given = record.0.lock().unwrap();
        // The session is named as a holder names it, and ours come last.
        let held = tauminus_domain::hold::HeldId::from_bytes(opened.get().to_be_bytes());
        assert_eq!(held.to_string(), opened.hex());
        let mut want = shell.env.clone();
        want.extend(pairs(&[
            ("TAUMINUS_SESSION", &opened.hex()),
            ("TAUMINUS_ENDPOINT", "/run/a.sock"),
            ("TAUMINUS_HELPER", "/bin/tauminus"),
        ]));
        assert_eq!(given[0].env, want);
        assert_eq!(given[0].cwd, shell.cwd);
        assert_eq!(
            given[1].env[0],
            ("TAUMINUS_SESSION".to_owned(), agent.hex())
        );
        assert_eq!(shells.launch_folder(opened).as_deref(), Some("/srv/api"));
        assert_eq!(shells.launch_folder(agent).as_deref(), Some("/home/me"));
        assert_eq!(shells.launch_folder(SessionId::new(1)), None);
    }

    #[tokio::test]
    async fn a_terminal_opens_without_an_endpoint_or_a_helper() {
        let (shells, record, _) = told_shells(None, None);
        let size = TerminalSize::new(80, 24).unwrap();
        let id = shells.open(&in_folder(), size, Silent).unwrap();
        assert_eq!(
            record.0.lock().unwrap()[0].env,
            pairs(&[("TAUMINUS_SESSION", &id.hex())])
        );
    }

    #[test]
    fn a_path_that_is_not_a_found_shell_is_refused() {
        for path in ["/usr/bin/python3", "/bin/bash -c id", "bash", ""] {
            assert_eq!(
                shells().with_shell(in_folder(), Some(path)),
                Err(UnknownShell(path.to_owned())),
                "{path}"
            );
        }
        // Without a finder nothing but the default starts.
        let bare = LocalShells::new(
            Arc::new(Unused),
            Arc::new(SessionManager::new(SessionConfig::default())),
        );
        assert_eq!(bare.shells(), []);
        assert!(bare.with_shell(in_folder(), Some("/bin/bash")).is_err());
    }
}
