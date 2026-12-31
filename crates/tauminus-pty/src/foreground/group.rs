// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The passive observer's process adapter for Linux and macOS (ADR 0051,
//! #1051, #1052): which agent CLI runs in front of a local shell, and when
//! it exits.
//!
//! The rules here do no I/O. They read the system through [`ProcFs`], which
//! `super::linux` implements over `/proc` and pidfds and `super::libproc`
//! over sysctl, libproc and kqueue, and which tests replace with a fixed
//! process table. The text below names Linux's sources.
//!
//! # A read
//!
//! [`GroupProbe::read`] lists `/proc` once for the whole batch. For each
//! root it checks that the shell is still the one its session started (the
//! same start time), then takes the terminal's foreground process group
//! from the shell's own `stat` (`tpgid`). The shell's group in front is the
//! prompt. Another group is what runs in front: its members are the
//! processes in that group, in the shell's session and on its terminal.
//! Only they are inspected. The group's leader may be gone while a member
//! lives on, so no member is skipped for not being the leader.
//!
//! PowerShell has no job control: what it runs stays in its own group. When
//! the shell is `pwsh` and its own group is in front, the members are the
//! processes in that group below the shell; none is the prompt. A
//! background job it started is one of them, so an agent beside it cannot
//! be told apart, as in the Windows walk, and one below the job's host
//! (`pwsh -s`) is not in front. `Start-ThreadJob` has no host, so an agent
//! in one reads as in front.
//!
//! A member is an agent only by evidence beyond its name: its executable
//! is where the catalog says a vendor's installer or package puts the
//! product's native binary, or the command in the product's own Homebrew
//! folder, or Node runs a catalog script that is the session, or the process
//! shows what the product's slot names ([`ProcessEvidence`], #1130): a file
//! of its own it keeps open, the script or launcher its Python runs, or the
//! script Node runs in its Homebrew folder. A one-shot
//! invocation is another process. Exactly one agent, with every other
//! member running below it (its tools) or a wrapper it runs below (a shell
//! script, Node starting Codex), is a [`ForegroundRead::Candidate`]. Any
//! other member beside it (a pipe, a second agent) makes the read
//! [`ForegroundRead::OtherProcess`], since which of them the user works in
//! cannot be told. Once chosen, the agent and the shell are read again: the
//! agent must still be the same process in the same group (under `pwsh`,
//! still below the shell), and the shell's foreground group must not have
//! moved.
//!
//! At the prompt, a stopped process in the shell's session, the agent last
//! found there by its pid and start time, or a verified agent in one of its
//! background jobs, makes the read
//! [`Unavailable::Suspended`] rather than [`ForegroundRead::NoForeground`]:
//! Ctrl+Z and `bg` leave the agent alive, and only its exit wait or a later
//! prompt with no such process ends its run.
//!
//! Command lines are read only for interpreters and agents, and the paths of
//! open files only for a binary of a product's name; both are checked here
//! and then dropped: no path, argument or process id leaves this module
//! except as the opaque [`ProcessIdentity`] of a verified agent.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tauminus_app::ports::{
    ExitCallback, ExitWatch, ExitWatchError, ForegroundProbe, ForegroundRead, ObserverCapability,
    ProbeRoot, ProcessIdentity, ReadFailure, Unavailable,
};
use tauminus_domain::agent_inventory::{homebrew_file, homebrew_program};
use tauminus_domain::agent_product::evidence::{self, ProcessEvidence};
use tauminus_domain::agent_product::{AgentProduct, EntryKind, EntryPoint, by_entry_point};

use super::identity::{Kind, Run, agent, launcher, node, observed, verified_read};
use super::roots::{RootLease, Roots, Shell};

/// How many processes one root's read may inspect.
const MAX_INSPECTED: usize = 32;

/// The session of a process whose session could not be read: it may be any.
pub(crate) const NO_SESSION: i32 = -1;

/// One process's `/proc/<pid>/stat` or its macOS record, the fields a read
/// uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stat {
    pub pid: u32,
    pub parent: u32,
    /// Its process group.
    pub group: i32,
    /// Its session, or [`NO_SESSION`] when the system did not say.
    pub session: i32,
    /// Its controlling terminal's device number, 0 for none.
    pub tty: i32,
    /// The foreground process group of its controlling terminal, or -1.
    pub foreground: i32,
    /// State `T` or `t`: stopped by a signal or a tracer.
    pub stopped: bool,
    /// Its start time, in clock ticks after boot on Linux and microseconds
    /// of the clock on macOS: with the pid, it survives pid reuse.
    pub start: u64,
}

impl Stat {
    /// Parses a Linux `/proc/<pid>/stat` line. The command name may hold spaces
    /// and parentheses, so the fields start after the last `)`.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let (head, rest) = line.rsplit_once(") ")?;
        let pid = head.split_once(" (")?.0.trim().parse().ok()?;
        // Field 3 (state) is the first after the name; start time is 22.
        let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
        let field = |n: usize| fields.get(n - 3).copied();
        let state = field(3)?;
        Some(Self {
            pid,
            parent: field(4)?.parse().ok()?,
            group: field(5)?.parse().ok()?,
            session: field(6)?.parse().ok()?,
            tty: field(7)?.parse().ok()?,
            foreground: field(8)?.parse().ok()?,
            stopped: matches!(state, "T" | "t"),
            start: field(22)?.parse().ok()?,
        })
    }

    fn identity(&self) -> ProcessIdentity {
        ProcessIdentity::new(self.pid, self.start)
    }
}

/// Why a process could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// It exited, or its id names no process.
    Gone,
    /// The system denied access to it.
    Denied,
    /// The read failed for another reason.
    Failed,
}

/// The system calls a read needs. One `/proc` pass per batch.
pub(crate) trait ProcFs: Send + Sync + 'static {
    /// Every process's stat, from one pass. `None` when `/proc` could not
    /// be listed.
    fn processes(&self) -> Option<Vec<Stat>>;

    /// Whether a later start always reads as a later time. Linux counts from
    /// boot; macOS reads the clock, which may be set back between a parent's
    /// start and its child's.
    fn starts_in_order(&self) -> bool {
        true
    }

    /// One process's stat, read now.
    fn stat(&self, pid: u32) -> Result<Stat, Refused>;

    /// The path of its executable, as the kernel resolved it.
    fn executable(&self, pid: u32) -> Result<String, Refused>;

    /// Its arguments, `arguments[0]` the program.
    fn arguments(&self, pid: u32) -> Result<Vec<String>, Refused>;

    /// The file `path` names for the process, relative to its working
    /// directory, with every symbolic link followed: npm runs a package's
    /// script as `node .../node_modules/.bin/<name>`, a link to it. `None`
    /// when it cannot be resolved; the path is then read as given.
    fn resolve(&self, pid: u32, path: &str) -> Option<String>;

    /// The files it has open, by path; none is opened or read.
    fn open_files(&self, pid: u32) -> Result<Vec<String>, Refused>;

    /// Registers a one-shot wait for `process` to exit.
    fn watch(
        &self,
        process: ProcessIdentity,
        exited: ExitCallback,
    ) -> Result<Box<dyn ExitWatch>, ExitWatchError>;
}

/// The adapter: the roots it minted and the system it reads.
pub(crate) struct GroupProbe<P> {
    fs: P,
    roots: Arc<Roots>,
    /// The agent each root last read as a [`ForegroundRead::Candidate`], the
    /// only one its run can be bound to.
    found: Mutex<HashMap<ProbeRoot, ProcessIdentity>>,
}

impl<P: ProcFs> GroupProbe<P> {
    pub(crate) fn new(fs: P) -> Self {
        Self {
            fs,
            roots: Arc::default(),
            found: Mutex::default(),
        }
    }

    /// Mints a root for the shell `pid` a session just started, bound to
    /// its start time. `None` when the shell cannot be read.
    pub(crate) fn register(&self, pid: u32) -> Option<RootLease> {
        let start = self.fs.stat(pid).ok()?.start;
        Some(self.roots.mint(Shell {
            pid,
            created: start,
        }))
    }

    /// Reads one shell. `last` is the agent it was last found with.
    fn read_shell(
        &self,
        table: &Table,
        shell: Shell,
        last: Option<ProcessIdentity>,
    ) -> ForegroundRead {
        let Some(me) = table.by_pid.get(&shell.pid) else {
            return ForegroundRead::Unavailable(Unavailable::RootUnknown);
        };
        if me.start != shell.created {
            // The id now names another process: the shell ended.
            return ForegroundRead::Unavailable(Unavailable::RootUnknown);
        }
        if me.tty == 0 || me.foreground <= 0 || me.session == NO_SESSION {
            // No controlling terminal: nothing can be in front of it. Or no
            // session, so what is on the terminal cannot be told.
            return ForegroundRead::Failed(ReadFailure::Identity);
        }
        let own = me.foreground == me.group;
        let members: Vec<&Stat> = table
            .on_terminal(me)
            .filter(|p| p.group == me.foreground)
            // An ended command's orphans stay in the shell's own group.
            .filter(|p| !own || table.ancestors(p.pid).contains(&me.pid))
            .collect();
        if own {
            if members.is_empty() {
                return self.at_prompt(table, me, last);
            }
            // A shell that cannot be read is no proof of a prompt.
            match self.is_pwsh(shell.pid) {
                Err(reason) => return refusal(reason),
                Ok(false) => return self.at_prompt(table, me, last),
                Ok(true) => {}
            }
        }
        if members.is_empty() || members.len() > MAX_INSPECTED {
            // The group is being torn down, or too large to tell.
            return ForegroundRead::OtherProcess;
        }
        let mut agents = Vec::new();
        let mut wrappers = Vec::new();
        let mut refused = None;
        for member in &members {
            match self.kind(member.pid) {
                Ok(Kind::Agent(product, run)) => agents.push((**member, product, run)),
                Ok(Kind::Wrapper) => wrappers.push(member.pid),
                // Exited since the pass: no longer a member.
                Ok(Kind::Other) | Err(Refused::Gone) => {}
                Err(reason) => refused = Some(worse(refused, reason)),
            }
        }
        // A product's own children of the same product, as Node restarting
        // itself with other options, are part of its run, and so is any
        // product's one-shot command below it: a tool it runs, as an MCP
        // server or `codex exec`.
        let outermost: Vec<_> = agents
            .iter()
            .filter(|(agent, product, run)| {
                let above = table.ancestors(agent.pid);
                !agents.iter().any(|(other, same, _)| {
                    above.contains(&other.pid) && (same == product || *run == Run::OneShot)
                })
            })
            .copied()
            .collect();
        let [(front, product, run)] = outermost[..] else {
            return match (agents.is_empty(), refused) {
                (true, Some(reason)) => refusal(reason),
                _ => ForegroundRead::OtherProcess,
            };
        };
        let above = table.ancestors(front.pid);
        let alone = members.iter().all(|member| {
            member.pid == front.pid
                || table.ancestors(member.pid).contains(&front.pid)
                || (wrappers.contains(&member.pid) && above.contains(&member.pid))
        });
        if !alone {
            return ForegroundRead::OtherProcess;
        }
        // Read both again: the agent is still that process in that group,
        // and the terminal's foreground did not move meanwhile.
        let again = |pid, same: &dyn Fn(Stat) -> bool| match self.fs.stat(pid) {
            Ok(now) => Ok(same(now)),
            Err(Refused::Gone) => Ok(false),
            // Neither the same nor another: it cannot be told.
            Err(reason) => Err(reason),
        };
        let unchanged = again(front.pid, &|now| {
            now.start == front.start && now.group == me.foreground
        })
        .and_then(|still| {
            let unmoved = again(shell.pid, &|now| {
                now.start == shell.created && now.foreground == me.foreground
            })?;
            // The members come from one pass: a wrapper that exited since
            // leaves an orphan in the shell's own group.
            Ok(still && unmoved && (!own || self.is_below(front.pid, shell.pid)?))
        });
        match unchanged {
            Ok(true) => verified_read(product, run, front.identity()),
            Ok(false) => ForegroundRead::OtherProcess,
            Err(reason) => refusal(reason),
        }
    }

    /// The shell's own group is in front. A stopped process in its session,
    /// or a verified agent in a background job, still lives: suspended. The
    /// agent it was `last` found with needs no second look at its program:
    /// its pid and start time in the pass are proof that it lives, however
    /// many jobs there are and whichever of them cannot be read. If the pass
    /// missed it, its own record tells.
    fn at_prompt(&self, table: &Table, me: &Stat, last: Option<ProcessIdentity>) -> ForegroundRead {
        let jobs: Vec<&Stat> = table
            .on_terminal(me)
            .filter(|p| p.group != me.group)
            .collect();
        if jobs.iter().any(|p| p.stopped || last == Some(p.identity())) {
            return ForegroundRead::Unavailable(Unavailable::Suspended);
        }
        if let Some(last) = last
            && !table.by_pid.contains_key(&last.pid())
        {
            match self.fs.stat(last.pid()) {
                Ok(now) if now.identity() == last => {
                    return ForegroundRead::Unavailable(Unavailable::Suspended);
                }
                Ok(_) | Err(Refused::Gone) => {}
                Err(reason) => return refusal(reason),
            }
        }
        let agent_alive = jobs
            .iter()
            .take(MAX_INSPECTED)
            .any(|p| matches!(self.kind(p.pid), Ok(Kind::Agent(_, Run::Session))));
        if agent_alive {
            ForegroundRead::Unavailable(Unavailable::Suspended)
        } else {
            ForegroundRead::NoForeground
        }
    }

    /// Whether `pid` is PowerShell, which runs programs in its own group.
    fn is_pwsh(&self, pid: u32) -> Result<bool, Refused> {
        let path = self.fs.executable(pid)?;
        Ok(path.rsplit('/').next() == Some("pwsh"))
    }

    /// Whether `pid`'s parents, read now, reach `ancestor`. A parent that is
    /// gone, a reused id or a chain past the bound is not below it.
    fn is_below(&self, pid: u32, ancestor: u32) -> Result<bool, Refused> {
        let stat = |pid| match self.fs.stat(pid) {
            Ok(stat) => Ok(Some(stat)),
            Err(Refused::Gone) => Ok(None),
            Err(reason) => Err(reason),
        };
        let Some(mut child) = stat(pid)? else {
            return Ok(false);
        };
        for _ in 0..MAX_INSPECTED {
            let Some(parent) = stat(child.parent)? else {
                return Ok(false);
            };
            if self.fs.starts_in_order() && parent.start > child.start {
                return Ok(false);
            }
            if parent.pid == ancestor {
                return Ok(true);
            }
            child = parent;
        }
        Ok(false)
    }

    fn kind(&self, pid: u32) -> Result<Kind, Refused> {
        let executable = self.fs.executable(pid)?;
        identify(
            &executable,
            || self.fs.arguments(pid),
            |path| self.fs.resolve(pid, path),
            || self.fs.open_files(pid),
        )
    }
}

impl<P: ProcFs> ForegroundProbe for GroupProbe<P> {
    fn capability(&self) -> ObserverCapability {
        ObserverCapability::Supported
    }

    fn read(&self, roots: &[ProbeRoot]) -> Vec<ForegroundRead> {
        let shells: Vec<Option<Shell>> = roots.iter().map(|&root| self.roots.get(root)).collect();
        if shells.iter().all(Option::is_none) {
            return vec![ForegroundRead::Unavailable(Unavailable::RootUnknown); roots.len()];
        }
        let Some(list) = self.fs.processes() else {
            return shells
                .iter()
                .map(|shell| match shell {
                    Some(_) => ForegroundRead::Failed(ReadFailure::Snapshot),
                    None => ForegroundRead::Unavailable(Unavailable::RootUnknown),
                })
                .collect();
        };
        let table = Table::new(list, self.fs.starts_in_order());
        let mut found = self.found.lock().unwrap_or_else(PoisonError::into_inner);
        found.retain(|&root, _| self.roots.get(root).is_some());
        roots
            .iter()
            .zip(shells)
            .map(|(&root, shell)| {
                let Some(shell) = shell else {
                    return ForegroundRead::Unavailable(Unavailable::RootUnknown);
                };
                let read = self.read_shell(&table, shell, found.get(&root).copied());
                if let ForegroundRead::Candidate(agent) = &read {
                    found.insert(root, agent.process);
                }
                read
            })
            .collect()
    }

    fn watch_exit(
        &self,
        process: ProcessIdentity,
        exited: ExitCallback,
    ) -> Result<Box<dyn ExitWatch>, ExitWatchError> {
        self.fs.watch(process, exited)
    }
}

/// One `/proc` pass, indexed by pid once per batch.
struct Table {
    by_pid: HashMap<u32, Stat>,
    /// [`ProcFs::starts_in_order`].
    in_order: bool,
}

impl Table {
    fn new(list: Vec<Stat>, in_order: bool) -> Self {
        Self {
            in_order,
            by_pid: list.into_iter().map(|stat| (stat.pid, stat)).collect(),
        }
    }

    /// The other processes in `me`'s session on its terminal, by pid, with any
    /// there whose session is not known.
    fn on_terminal<'a>(&'a self, me: &'a Stat) -> impl Iterator<Item = &'a Stat> + 'a {
        let mut found: Vec<&Stat> = self
            .by_pid
            .values()
            .filter(move |p| p.pid != me.pid && p.tty == me.tty)
            .filter(|p| p.session == me.session || p.session == NO_SESSION)
            .collect();
        found.sort_unstable_by_key(|p| p.pid);
        found.into_iter()
    }

    /// `pid`'s parents, nearest first, as far as the table goes. A parent
    /// that started after its child is a reused id, where the chain stops,
    /// if start times tell the order at all.
    fn ancestors(&self, pid: u32) -> Vec<u32> {
        let mut chain = Vec::new();
        let mut at = self.by_pid.get(&pid);
        while let Some(child) = at {
            let Some(parent) = self.by_pid.get(&child.parent) else {
                break;
            };
            if (self.in_order && parent.start > child.start) || chain.contains(&parent.pid) {
                break;
            }
            chain.push(parent.pid);
            at = Some(parent);
        }
        chain
    }
}

/// What a process is, from its executable path and, only when needed, its
/// arguments.
fn identify(
    executable: &str,
    arguments: impl FnOnce() -> Result<Vec<String>, Refused>,
    resolve: impl FnOnce(&str) -> Option<String>,
    open_files: impl FnOnce() -> Result<Vec<String>, Refused>,
) -> Result<Kind, Refused> {
    let name = executable.rsplit('/').next().unwrap_or_default();
    // A catalog native entry point, a vendor installer's release or a
    // package's binary, or the command of a Homebrew keg or cask.
    let native =
        observed(by_entry_point(executable, EntryKind::Native).chain(homebrew_program(executable)));
    if let Some((product, _)) = native {
        let arguments = arguments()?;
        return Ok(agent(product, arguments.get(1..).unwrap_or_default()));
    }
    // A name in a shared folder proves nothing: the product's own file must
    // be open too.
    if let Some((product, own)) = processes().find_map(|(product, evidence)| match evidence {
        ProcessEvidence::OpenFile { image, file } if image == name => Some((product, file)),
        _ => None,
    }) {
        if !open_files()?.iter().any(|file| lies_at(file, own)) {
            return Ok(Kind::Other);
        }
        let arguments = arguments()?;
        return Ok(agent(product, arguments.get(1..).unwrap_or_default()));
    }
    // A framework build on macOS (Homebrew, python.org) runs on as the app
    // inside it, with the arguments it was given.
    let python = executable.ends_with("/Resources/Python.app/Contents/MacOS/Python")
        || name
            .strip_prefix("python")
            .is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
    if python {
        return Ok(python_run(executable, &arguments()?, resolve));
    }
    Ok(match name {
        // A script the user ran, which an agent may run below.
        "sh" | "bash" | "dash" | "zsh" | "fish" | "ksh" => Kind::Wrapper,
        // The host of a background job (`pwsh -s`) outlives the prompt.
        "pwsh" => {
            if serves(&arguments()?) {
                Kind::Other
            } else {
                Kind::Wrapper
            }
        }
        "node" | "nodejs" => {
            let mut arguments = arguments()?;
            let after = arguments.get_mut(1..).unwrap_or_default();
            // The script is the first argument that is not an option.
            if let Some(at) = after.iter().position(|a| !a.starts_with('-'))
                && let Some(real) = resolve(&after[at])
            {
                // Cursor's Homebrew launcher passes only these valueless Node
                // switches. Anything else could consume this path as data or
                // select evaluation or syntax checking instead of running it.
                let launcher_switches = after[..at].iter().all(|argument| {
                    matches!(argument.as_str(), "--disable-sigusr1" | "--use-system-ca")
                });
                let own = processes().find(|(product, evidence)| {
                    launcher_switches
                        && matches!(evidence, ProcessEvidence::HomebrewScript { node, script }
                            if homebrew_file(*product, executable, node)
                                && homebrew_file(*product, &real, script))
                });
                if let Some((product, _)) = own {
                    return Ok(agent(product, &after[at + 1..]));
                }
                after[at] = real;
            }
            match node(after) {
                // A product that retitles itself shows only its title in
                // `/proc/<pid>/cmdline` once started: its run cannot be
                // verified past start-up, so it is never one here.
                Kind::Agent(product, _) if retitles(product) => Kind::Other,
                kind => kind,
            }
        }
        _ if launcher(name) => Kind::Wrapper,
        _ => Kind::Other,
    })
}

/// What Python is with these arguments: a product by its slot's evidence, or
/// any other script, module or code.
fn python_run(
    executable: &str,
    arguments: &[String],
    resolve: impl FnOnce(&str) -> Option<String>,
) -> Kind {
    let (found, after) = match arguments.get(1..).unwrap_or_default() {
        [isolated, inline, code, after @ ..] if isolated == "-I" && inline == "-c" => {
            let found = processes().find(|(_, evidence)| {
                matches!(evidence, ProcessEvidence::PythonInline { interpreter, line }
                    if lies_at(executable, interpreter) && code.lines().any(|l| l == *line))
            });
            (found.map(|(product, _)| product), after)
        }
        [script, after @ ..] if !script.starts_with('-') => {
            let Some(real) = resolve(script) else {
                return Kind::Other;
            };
            // A formula's command may be a console script in its keg.
            let brewed = observed(homebrew_program(&real).into_iter());
            let found = brewed.map(|(product, _)| product).or_else(|| {
                processes().find_map(|(product, evidence)| {
                    matches!(evidence, ProcessEvidence::PythonScript(scripts)
                        if scripts.iter().any(|own| lies_at(&real, own)))
                    .then_some(product)
                })
            });
            (found, after)
        }
        _ => return Kind::Other,
    };
    found.map_or(Kind::Other, |product| agent(product, after))
}

/// The observed products whose slot says what their Linux process shows.
fn processes() -> impl Iterator<Item = (AgentProduct, ProcessEvidence)> {
    evidence::observed().filter_map(|(product, presence)| Some((product, presence.process?)))
}

/// Whether `path` ends with `pattern`, an [`EntryPoint`] path.
fn lies_at(path: &str, pattern: &'static str) -> bool {
    EntryPoint {
        kind: EntryKind::Native,
        path: pattern,
    }
    .matches(path)
}

/// Whether `pwsh`'s options, which end at its script or command, start it in
/// server mode.
fn serves(arguments: &[String]) -> bool {
    for argument in arguments.iter().skip(1) {
        let is = |option: &str| argument.eq_ignore_ascii_case(option);
        if is("-s") || is("-servermode") {
            return true;
        }
        if !argument.starts_with('-') || is("-c") || is("-command") || is("-f") || is("-file") {
            return false;
        }
    }
    false
}

/// Whether `product`'s slot says Node running it retitles itself.
fn retitles(product: AgentProduct) -> bool {
    evidence::of(product)
        .and_then(|e| e.presence)
        .is_some_and(|presence| presence.retitles)
}

/// Denied outranks any other refusal.
fn worse(had: Option<Refused>, now: Refused) -> Refused {
    match (had, now) {
        (Some(Refused::Denied), _) | (_, Refused::Denied) => Refused::Denied,
        _ => now,
    }
}

fn refusal(reason: Refused) -> ForegroundRead {
    match reason {
        Refused::Denied => ForegroundRead::Unavailable(Unavailable::AccessDenied),
        Refused::Gone | Refused::Failed => ForegroundRead::Failed(ReadFailure::Identity),
    }
}

#[cfg(test)]
mod tests;
