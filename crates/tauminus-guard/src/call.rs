// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `tauminus` command (#1187): one request to the app over its local
//! endpoint, and the reply on stdout. A command asks as the terminal session
//! `TAUMINUS_SESSION` names, so every process in that terminal is one caller.

use std::ffi::OsString;
use std::io::{self, BufRead as _, Read, Write};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Map, Value};
use tauminus_domain::agent_call::{marked, report_text};
use tauminus_domain::agent_call_wire::{
    Call, ENDPOINT_VARIABLE, ErrorCode, Hook, MAX_LINE, Reply, SESSION_VARIABLE, Start, VERSION,
    Worktree, valid_task_name,
};

/// What `tauminus guide` prints, with or without the app.
const GUIDE: &str = include_str!("guide.txt");

const FAILED: u8 = 1;
const NO_APP: u8 = 69;

/// How long a reply may take. The app answers a `wait` within 50 seconds.
const PATIENCE: Duration = Duration::from_secs(120);
/// A hook holds up its CLI, and Codex gives one 5 seconds.
const HOOK_PATIENCE: Duration = Duration::from_secs(4);

/// For the command without one of its names.
pub(crate) const USAGE_ALL: &str =
    "usage: tauminus <ls | start | wait | read | send | stop | guide>";

const EMPTY_NAME: &str =
    "Write the name after =, for example --worktree=login, or use --worktree alone.";

const NAMES: [(&str, &str); 8] = [
    ("ls", "usage: tauminus ls"),
    (
        "start",
        "usage: tauminus start <cli> [--headless] [--worktree[=<name>]] <task> [-- <arg>...]",
    ),
    ("wait", "usage: tauminus wait [<id>]"),
    ("read", "usage: tauminus read <id>"),
    ("send", "usage: tauminus send <id> <text>"),
    ("stop", "usage: tauminus stop <id>"),
    ("guide", "usage: tauminus guide"),
    // A hook never says anything, so it has no line.
    ("hook", ""),
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Guide,
    /// A task or text of `-` still has to be read, and `start` its folder.
    Call(Call),
    Hook {
        cli: String,
        event: String,
        names: Vec<String>,
    },
    /// A hook whose arguments cannot be read does nothing.
    Silent,
    /// Wrong syntax: the line to print.
    Usage(&'static str),
}

/// Whether `name` is one of the command's.
pub(crate) fn knows(name: &str) -> bool {
    NAMES.iter().any(|(known, _)| *known == name)
}

/// Parses the words after `name`.
pub(crate) fn parse(name: &str, args: impl Iterator<Item = OsString>) -> Command {
    let words: Option<Vec<String>> = args.map(|word| word.into_string().ok()).collect();
    if name == "hook" {
        return words.and_then(hook_words).unwrap_or(Command::Silent);
    }
    let usage = NAMES
        .iter()
        .find(|(known, _)| *known == name)
        .map_or("", |(_, usage)| usage);
    let Some(words) = words else {
        return Command::Usage(usage);
    };
    let call = match (name, words.as_slice()) {
        ("guide", []) => return Command::Guide,
        ("start", _) => {
            return match start_words(words) {
                Ok(start) => Command::Call(Call::Start(start)),
                Err(line) => Command::Usage(line.unwrap_or(usage)),
            };
        }
        ("ls", []) => Call::Ls,
        ("wait", []) => Call::Wait { id: None },
        ("wait", [id]) => Call::Wait {
            id: Some(id.clone()),
        },
        ("read", [id]) => Call::Read { id: id.clone() },
        ("stop", [id]) => Call::Stop { id: id.clone() },
        ("send", [id, text]) => Call::Send {
            id: id.clone(),
            text: text.clone(),
        },
        _ => return Command::Usage(usage),
    };
    Command::Call(call)
}

/// `<cli> [--headless] [--worktree[=<name>]] <task> [-- <arg>...]`. An error
/// gives its own line, or `None` for the usage of `start`.
fn start_words(words: Vec<String>) -> Result<Start, Option<&'static str>> {
    let mut words = words.into_iter();
    let cli = words
        .next()
        .filter(|cli| !cli.is_empty() && !cli.starts_with('-'))
        .ok_or(None)?;
    let mut headless = false;
    let mut worktree = None;
    let task = loop {
        let word = words.next().ok_or(None)?;
        match word.as_str() {
            "--headless" if !headless => headless = true,
            "--worktree" if worktree.is_none() => worktree = Some(Worktree::Unnamed),
            flag if flag.starts_with("--worktree=") && worktree.is_none() => {
                let name = &flag["--worktree=".len()..];
                if name.is_empty() {
                    return Err(Some(EMPTY_NAME));
                }
                if !valid_task_name(name) {
                    return Err(None);
                }
                worktree = Some(Worktree::Named(name.to_owned()));
            }
            flag if flag.starts_with("--") => return Err(None),
            _ => break word,
        }
    };
    let args = match words.next().as_deref() {
        None => Vec::new(),
        Some("--") => words.collect(),
        Some(_) => return Err(None),
    };
    Ok(Start {
        cli,
        headless,
        folder: String::new(),
        task,
        args,
        worktree,
    })
}

/// `<cli> <event> [--env <name>]...`
fn hook_words(words: Vec<String>) -> Option<Command> {
    let mut words = words.into_iter();
    let (cli, event) = (words.next()?, words.next()?);
    let mut names = Vec::new();
    while let Some(flag) = words.next() {
        if flag != "--env" {
            return None;
        }
        names.push(words.next().filter(|name| !name.is_empty())?);
    }
    Some(Command::Hook { cli, event, names })
}

/// Why a command gives no reply to print.
#[derive(Debug)]
enum Failure {
    NotInTerminal,
    NotRunning,
    /// What to print, for exit code 1.
    Other(String),
}

fn too_large() -> Failure {
    Failure::Other(format!(
        "The request is over 1 MiB.\n({})",
        ErrorCode::TooLarge.as_str()
    ))
}

fn broken() -> Failure {
    Failure::Other("The reply from Tauminus cannot be read.".to_owned())
}

pub(crate) fn run(command: Command) -> ExitCode {
    match command {
        Command::Guide => print(GUIDE),
        Command::Usage(line) => {
            crate::say(io::stderr(), format_args!("{line}"));
            ExitCode::from(crate::USAGE)
        }
        Command::Silent => ExitCode::SUCCESS,
        Command::Hook { cli, event, names } => {
            // Not even a panic may say anything or fail the CLI's hook.
            std::panic::set_hook(Box::new(|_| {}));
            let _ = std::panic::catch_unwind(move || report(cli, event, &names));
            ExitCode::SUCCESS
        }
        Command::Call(call) => match answer(call) {
            Ok(text) => print(&text),
            Err(failure) => {
                let (code, line) = match &failure {
                    Failure::NotInTerminal => (NO_APP, "not in a Tauminus terminal"),
                    Failure::NotRunning => (NO_APP, "Tauminus is not running."),
                    Failure::Other(line) => (FAILED, line.as_str()),
                };
                crate::say(io::stderr(), format_args!("{line}"));
                ExitCode::from(code)
            }
        },
    }
}

fn print(text: &str) -> ExitCode {
    let mut out = io::stdout().lock();
    let written = out.write_all(text.as_bytes()).and_then(|()| out.flush());
    match written {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(FAILED),
    }
}

/// A variable with a value.
fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn answer(call: Call) -> Result<String, Failure> {
    let (Some(endpoint), Some(session)) = (variable(ENDPOINT_VARIABLE), variable(SESSION_VARIABLE))
    else {
        return Err(Failure::NotInTerminal);
    };
    let call = complete(call)?;
    let line = request(&session, &call);
    if line.len() > MAX_LINE {
        return Err(too_large());
    }
    let reply = parse_reply(&exchange(&endpoint, line, PATIENCE)?).ok_or_else(broken)?;
    if let Some(error) = reply.get("error") {
        let (message, code) = (text(error, "message"), text(error, "code"));
        let (Some(message), Some(code)) = (message, code) else {
            return Err(broken());
        };
        return Err(Failure::Other(format!("{message}\n({code})")));
    }
    render(&call, &reply).ok_or_else(broken)
}

/// Fills in what the arguments leave to the helper.
fn complete(mut call: Call) -> Result<Call, Failure> {
    match &mut call {
        Call::Start(start) => {
            if start.task == "-" {
                start.task = stdin_text()?;
            }
            let folder = std::env::current_dir()
                .map_err(|error| Failure::Other(format!("The current folder: {error}.")))?;
            start.folder = folder
                .into_os_string()
                .into_string()
                .map_err(|_| Failure::Other("The current folder is not UTF-8.".to_owned()))?;
        }
        Call::Send { text, .. } if text == "-" => *text = stdin_text()?,
        _ => {}
    }
    Ok(call)
}

/// Stdin up to one byte past what a request can hold.
fn read_input() -> io::Result<Vec<u8>> {
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_LINE as u64 + 1)
        .read_to_end(&mut input)?;
    Ok(input)
}

fn stdin_text() -> Result<String, Failure> {
    let input = read_input().map_err(|error| Failure::Other(format!("stdin: {error}.")))?;
    if input.len() > MAX_LINE {
        return Err(too_large());
    }
    String::from_utf8(input).map_err(|_| Failure::Other("stdin is not UTF-8.".to_owned()))
}

/// The request line.
fn request(session: &str, call: &Call) -> Vec<u8> {
    let mut fields = Map::new();
    let mut put = |name: &str, value: Value| {
        fields.insert(name.to_owned(), value);
    };
    put("v", VERSION.into());
    put("op", call.op().into());
    put("session", session.into());
    match call {
        Call::Ls => {}
        Call::Start(start) => {
            put("cli", start.cli.as_str().into());
            if start.headless {
                put("headless", true.into());
            }
            put("folder", start.folder.as_str().into());
            put("task", start.task.as_str().into());
            put("args", start.args.clone().into());
            match &start.worktree {
                None => {}
                Some(Worktree::Unnamed) => put("worktree", true.into()),
                Some(Worktree::Named(name)) => put("worktree", name.as_str().into()),
            }
        }
        Call::Wait { id } => {
            if let Some(id) = id {
                put("id", id.as_str().into());
            }
        }
        Call::Read { id } | Call::Stop { id } => put("id", id.as_str().into()),
        Call::Send { id, text } => {
            put("id", id.as_str().into());
            put("text", text.as_str().into());
        }
        Call::Hook(hook) => {
            put("cli", hook.cli.as_str().into());
            put("event", hook.event.as_str().into());
            put(
                "payload",
                serde_json::from_str(&hook.payload).unwrap_or(Value::Null),
            );
            let env = hook.env.iter();
            let env: Map<String, Value> = env
                .map(|(name, value)| (name.clone(), value.as_str().into()))
                .collect();
            put("env", env.into());
        }
    }
    let mut line = Value::Object(fields).to_string().into_bytes();
    line.push(b'\n');
    line
}

/// A reply of this version.
fn parse_reply(line: &[u8]) -> Option<Value> {
    let reply: Value = serde_json::from_slice(line).ok()?;
    (reply.get("v").and_then(Value::as_u64) == Some(VERSION)).then_some(reply)
}

fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name)?.as_str()
}

/// Ends `out` with exactly the LF it needs.
fn line(out: &mut String, text: &str) {
    out.push_str(text);
    if !text.ends_with('\n') {
        out.push('\n');
    }
}

/// `working`, or `working 4m` when the time is known.
fn state_and_time(value: &Value) -> Option<String> {
    let state = text(value, "state")?;
    Some(match text(value, "elapsed") {
        Some(elapsed) => format!("{state} {elapsed}"),
        None => state.to_owned(),
    })
}

/// What a reply to `call` prints.
fn render(call: &Call, reply: &Value) -> Option<String> {
    let mut out = String::new();
    match call {
        Call::Ls => {
            for agent in reply.get("agents")?.as_array()? {
                out.push_str(text(agent, "id")?);
                out.push(' ');
                out.push_str(text(agent, "cli")?);
                out.push(' ');
                out.push_str(&state_and_time(agent)?);
                if let Some(parent) = text(agent, "parent") {
                    out.push_str(" parent=");
                    out.push_str(parent);
                }
                out.push('\n');
            }
        }
        Call::Start(_) => {
            let (id, state) = (text(reply, "id")?, text(reply, "state")?);
            line(&mut out, &format!("{id} {state}"));
        }
        Call::Wait { .. } => match text(reply, "result") {
            Some(Reply::NONE_RUNNING) => line(&mut out, Reply::NONE_RUNNING),
            Some(Reply::STILL_RUNNING) => {
                line(&mut out, Reply::STILL_RUNNING);
                if reply.get("state").is_some() {
                    line(&mut out, &state_and_time(reply)?);
                }
            }
            Some(_) => return None,
            None => {
                let id = text(reply, "id")?;
                let dropped = reply.get("dropped").and_then(Value::as_u64);
                let said = match text(reply, "reason") {
                    Some(reason) => report_text(
                        id,
                        reason,
                        text(reply, "detail"),
                        text(reply, "path"),
                        text(reply, "branch"),
                        dropped.map_or(0, |count| usize::try_from(count).unwrap_or(usize::MAX)),
                        text(reply, "answer"),
                    ),
                    None => marked(id, &state_and_time(reply)?),
                };
                line(&mut out, &said);
            }
        },
        Call::Read { .. } => match text(reply, "kind")? {
            "answer" => line(&mut out, text(reply, "answer")?),
            "screen" => {
                line(&mut out, &state_and_time(reply)?);
                let screen = text(reply, "screen")?;
                if !screen.is_empty() {
                    line(&mut out, screen);
                }
            }
            _ => return None,
        },
        Call::Send { .. } => match text(reply, "result")? {
            result @ (Reply::DELIVERED | Reply::HELD) => line(&mut out, result),
            _ => return None,
        },
        Call::Stop { .. } => match text(reply, "result")? {
            Reply::STOP_REQUESTED => line(&mut out, Reply::STOP_REQUESTED),
            _ => return None,
        },
        // Written as it is, with nothing added.
        Call::Hook(_) => out.push_str(text(reply, "stdout")?),
    }
    Some(out)
}

/// Forwards one hook. `None` leaves stdout empty.
fn report(cli: String, event: String, names: &[String]) -> Option<()> {
    // Read first: a CLI whose payload nobody takes may count its hook failed.
    let input = read_input().ok()?;
    let endpoint = variable(ENDPOINT_VARIABLE)?;
    let session = variable(SESSION_VARIABLE)?;
    if input.len() > MAX_LINE {
        return None;
    }
    let payload = String::from_utf8(input).ok()?;
    serde_json::from_str::<Value>(&payload).ok()?;
    let env = names
        .iter()
        .filter_map(|name| Some((name.clone(), variable(name)?)))
        .collect();
    let call = Call::Hook(Hook {
        cli,
        event,
        payload,
        env,
    });
    let line = request(&session, &call);
    if line.len() > MAX_LINE {
        return None;
    }
    let reply = parse_reply(&exchange(&endpoint, line, HOOK_PATIENCE).ok()?)?;
    print(&render(&call, &reply)?);
    Some(())
}

/// Sends the request and reads the reply line, giving up after `patience`.
fn exchange(endpoint: &str, request: Vec<u8>, patience: Duration) -> Result<Vec<u8>, Failure> {
    let (send, receive) = mpsc::channel();
    let endpoint = endpoint.to_owned();
    // A pipe on Windows has no read timeout, so the talk gets its own thread.
    std::thread::spawn(move || {
        let _ = send.send(talk(&endpoint, &request));
    });
    receive
        .recv_timeout(patience)
        .unwrap_or(Err(Failure::NotRunning))
}

fn talk(endpoint: &str, request: &[u8]) -> Result<Vec<u8>, Failure> {
    let mut stream = connect(endpoint).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ResourceBusy => Failure::NotRunning,
        _ => Failure::Other(format!("Cannot connect to Tauminus: {error}.")),
    })?;
    // An app that answers before it read all of this is heard all the same.
    let _ = stream.write_all(request);
    let mut reply = Vec::new();
    let mut read = io::BufReader::new((&mut stream).take(MAX_LINE as u64 + 1));
    read.read_until(b'\n', &mut reply)
        .map_err(|_| Failure::NotRunning)?;
    if reply.len() > MAX_LINE {
        return Err(broken());
    }
    if reply.last() != Some(&b'\n') {
        return Err(Failure::NotRunning);
    }
    Ok(reply)
}

#[cfg(unix)]
fn connect(endpoint: &str) -> io::Result<std::os::unix::net::UnixStream> {
    // A relative path would reach a socket in whatever folder the caller is in.
    if !std::path::Path::new(endpoint).is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the endpoint is not an absolute path",
        ));
    }
    std::os::unix::net::UnixStream::connect(endpoint)
}

#[cfg(windows)]
fn connect(endpoint: &str) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

    // Another form of name would send the request to another computer.
    if !endpoint.starts_with(r"\\.\pipe\") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the endpoint is not a pipe of this computer",
        ));
    }
    let busy = i32::try_from(ERROR_PIPE_BUSY).ok();
    let started = std::time::Instant::now();
    loop {
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            // The server may learn who calls and may not act as the caller.
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(endpoint);
        match opened {
            Err(error) if error.raw_os_error() == busy => {
                if started.elapsed() > Duration::from_secs(10) {
                    return Err(io::ErrorKind::ResourceBusy.into());
                }
                // Every instance has a caller; the next one is made at once.
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a command-line process with no async runtime"
                )]
                std::thread::sleep(Duration::from_millis(20));
            }
            // Anyone may take the name while the app is not running. The app
            // sets this user as the owner, also when it runs elevated.
            Ok(pipe) if !crate::winsys::owns_pipe(&pipe)? => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "another user listens at the endpoint",
                ));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests;
