// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Launch plans (spec 9.1-R1, 9.1-R2, 27-R7, ADR 0037): the argv and the
//! environment for one agent CLI. Normal applies the CLI's own policy.
//!
//! A plan is an argv, never a shell line: the runtime that starts it quotes
//! each word for the host's OS, so no user text is read by a shell. The
//! executable comes from the host's inventory (4.5-R3), or from the user
//! for a custom command.
//!
//! # What Tauminus passes
//!
//! Before the user's arguments: `--session-id <uuid>` for a new Claude Code
//! conversation, and the CLI's own flag for YOLO ([`yolo_args`]). Normal passes
//! no approval setting.
//!
//! A user argument that would set an approval mode, or turn approvals off, refuses the launch instead of guessing which value the CLI keeps.
//! Flags that approve tools ahead of time (`--allowedTools`) count as turning
//! approvals off. The check is conservative: a word that looks like one of
//! these flags is refused even where it is the value of another flag.
//! After `--` every word is an operand. `OpenCode` workers refuse operands.
//!
//! # Environment
//!
//! `TAUMINUS_AGENT` with the launch's key, and `TAUMINUS_SESSION` with the
//! runtime session's token when the launch has one. Nothing else: no vault
//! secret, no forwarded agent (spec 27).
//!
//! # Limits
//!
//! At most [`MAX_ARGS`] user arguments and [`MAX_ARG_BYTES`] bytes in all.

use std::sync::Arc;

use tauminus_app::agents::StartRequest;
use tauminus_app::ports::{AgentInventory, FoundAgent, InventoryError};
use tauminus_app::settings::SettingsBook;
use tauminus_domain::agent_launch::{
    AgentCli, AgentMode, LaunchToken, codex_command, custom_executable,
};
use tauminus_domain::agent_product::{AgentProduct, Key};
use tauminus_domain::agent_status::Source;
use tauminus_domain::settings::Value;
use tauminus_domain::{HostRef, OsFamily};
use thiserror::Error;

use crate::capability::capabilities;

pub use tauminus_domain::agent_launch::{MAX_ARG_BYTES, MAX_ARGS};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LaunchError {
    #[error("Not installed on {host}")]
    NotInstalled { cli: AgentCli, host: String },
    #[error("the executable is empty or holds a control character")]
    BadExecutable,
    #[error("enter the full path to the custom executable on this host")]
    BadCustomExecutable,
    #[error("at most {MAX_ARGS} arguments")]
    TooManyArgs,
    #[error("the arguments are at most {MAX_ARG_BYTES} bytes in all")]
    ArgsTooLong,
    #[error("an argument cannot hold a NUL character")]
    Nul,
    #[error("Check the agent's launch arguments in Settings.")]
    SavedArguments,
    #[error("Cannot start {cli} with {flag}. Remove it from the launch arguments.")]
    Reserved { cli: AgentCli, flag: String },
    #[error("YOLO is available only for agents on this computer.")]
    NoRevocableMode,
    #[error(
        "YOLO requires a verified CLI version and current local grant. Rescan Agent CLIs and review the selection."
    )]
    UnverifiedElevation,
    #[error(
        "YOLO requires a new interactive session. Remove unsupported arguments (you can keep --model) or turn off YOLO."
    )]
    UnsupportedYoloArguments,
    #[error("this CLI has no approval-mode arguments")]
    NoApprovalMode,
    #[error("the conversation id is not one this agent takes at launch")]
    BadConversation,
    #[error(transparent)]
    Inventory(#[from] InventoryError),
}

/// What to launch.
#[derive(Clone, PartialEq, Eq)]
pub struct LaunchRequest {
    pub cli: AgentCli,
    /// Approval mode for this launch (spec 27-R1, 27-R2, ADR 0038).
    pub mode: AgentMode,
    /// The user's arguments, as words.
    pub args: Vec<String>,
    /// The launch's own key, for `TAUMINUS_AGENT`.
    pub agent: LaunchToken,
    /// The runtime session's token, for `TAUMINUS_SESSION`.
    pub session: Option<LaunchToken>,
    /// How the host runs commands.
    pub family: OsFamily,
    /// The executable of a custom command; ignored for the others.
    pub executable: Option<String>,
    /// The conversation id the launch gives the agent's new conversation, for
    /// the CLIs that take one (Claude Code, `--session-id`). It must be a UUID
    /// in lower-case hex, or the plan is refused: nothing else reaches the
    /// command line as an id.
    pub conversation: Option<String>,
}

impl std::fmt::Debug for LaunchRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchRequest")
            .field("cli", &self.cli)
            .field("mode", &self.mode)
            .field("family", &self.family)
            .finish_non_exhaustive()
    }
}

/// Whether `text` is a UUID in lower-case hex, `8-4-4-4-12`: the shape of a
/// Claude Code conversation id, and the only shape the launch passes to it.
#[must_use]
pub fn is_conversation_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

/// The argv and environment of one launch.
#[derive(Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub cli: AgentCli,
    /// Mode enforced by the arguments in this plan, when the CLI has such flags.
    pub mode: Option<AgentMode>,
    /// The executable first.
    pub argv: Vec<String>,
    pub env: Vec<(&'static str, String)>,
    /// The strongest status source this launch has.
    pub status: Source,
}

impl std::fmt::Debug for LaunchPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchPlan")
            .field("cli", &self.cli)
            .field("mode", &self.mode)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// Approval arguments this adapter supplies at launch in YOLO mode
/// (spec 27-R2, ADR 0038). An empty slice means that Tauminus passes no
/// approval setting to this CLI.
#[must_use]
pub fn yolo_args(cli: AgentCli) -> &'static [&'static str] {
    match cli {
        AgentCli::ClaudeCode => &["--permission-mode", "bypassPermissions"],
        AgentCli::Codex => &["--dangerously-bypass-approvals-and-sandbox"],
        AgentCli::GeminiCli => &["--yolo"],
        AgentCli::OpenCode | AgentCli::Custom => &[],
    }
}

/// Why a found CLI is not offered YOLO (#1040).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YoloBlocker {
    /// The adapter has no approval-skipping mode: `OpenCode`, a custom command.
    NoApprovalMode,
    /// The install reported no version, or one that is not a release number.
    UnknownVersion,
    /// A pre-release, a build or a release no fixture has checked.
    UnverifiedVersion,
}

/// What keeps `found` from YOLO, or `None` when it is a stable release in an
/// adapter family covered by launch fixtures. Codex must be an exact
/// verified release ([`YOLO_CODEX_VERSIONS`]).
///
/// [`YOLO_CODEX_VERSIONS`]: tauminus_domain::agent_launch::YOLO_CODEX_VERSIONS
#[must_use]
pub fn yolo_blocker(cli: AgentCli, found: &FoundAgent) -> Option<YoloBlocker> {
    if yolo_args(cli).is_empty() {
        return Some(YoloBlocker::NoApprovalMode);
    }
    let Some(version) = found
        .version
        .as_deref()
        .and_then(|v| semver::Version::parse(v).ok())
    else {
        return Some(YoloBlocker::UnknownVersion);
    };
    let verified = version.pre.is_empty()
        && version.build.is_empty()
        && match cli {
            AgentCli::Codex => tauminus_domain::agent_launch::YOLO_CODEX_VERSIONS
                .contains(&version.to_string().as_str()),
            AgentCli::ClaudeCode => version.major == 2,
            AgentCli::GeminiCli => version.major == 0 && version.minor >= 20,
            AgentCli::Custom | AgentCli::OpenCode => false,
        };
    (!verified).then_some(YoloBlocker::UnverifiedVersion)
}

/// Only stable releases in the adapter families covered by launch fixtures.
#[must_use]
pub fn supports_yolo(cli: AgentCli, found: &FoundAgent) -> bool {
    yolo_blocker(cli, found).is_none()
}

/// Checks whether the adapter can enforce the mode throughout the launch.
pub fn check_mode(host: &HostRef, cli: AgentCli, mode: AgentMode) -> Result<(), LaunchError> {
    if mode == AgentMode::Yolo {
        if matches!(host, HostRef::Saved(_)) {
            // The saved-host adapters have no per-tool revocation for a running CLI.
            return Err(LaunchError::NoRevocableMode);
        }
        if yolo_args(cli).is_empty() {
            return Err(LaunchError::NoApprovalMode);
        }
    }
    Ok(())
}

/// Builds a plan when the executable alone determines the launch arguments.
/// YOLO needs the version from inventory: use [`Launcher::plan`].
///
/// # Errors
/// [`LaunchError`] for arguments over the limits, with a NUL, or setting a
/// flag Tauminus passes, and for an empty executable or one with a control
/// character.
pub fn plan(executable: &str, request: &LaunchRequest) -> Result<LaunchPlan, LaunchError> {
    if request.mode == AgentMode::Yolo {
        return Err(LaunchError::UnverifiedElevation);
    }
    direct_plan(executable, request)
}

fn direct_plan(executable: &str, request: &LaunchRequest) -> Result<LaunchPlan, LaunchError> {
    build_plan(executable, request, false)
}

fn build_plan(
    executable: &str,
    request: &LaunchRequest,
    worker: bool,
) -> Result<LaunchPlan, LaunchError> {
    let mode_args = match request.mode {
        AgentMode::Normal => &[][..],
        AgentMode::Yolo => yolo_args(request.cli),
    };
    check_args(request.cli, &request.args, worker)?;
    if request.mode == AgentMode::Yolo && !interactive_yolo_args(request.cli, &request.args, worker)
    {
        return Err(LaunchError::UnsupportedYoloArguments);
    }
    if let Some(id) = &request.conversation
        && (request.cli != AgentCli::ClaudeCode || !is_conversation_uuid(id))
    {
        return Err(LaunchError::BadConversation);
    }
    if executable.is_empty() || executable.chars().any(char::is_control) {
        return Err(LaunchError::BadExecutable);
    }
    let mut argv = vec![executable.to_owned()];
    let status = capabilities(request.cli, Some(request.family)).status;
    argv.extend(mode_args.iter().copied().map(str::to_owned));
    if request.cli == AgentCli::ClaudeCode
        && let Some(id) = &request.conversation
    {
        argv.extend(["--session-id".into(), id.clone()]);
    }
    argv.extend(request.args.iter().cloned());
    let mut env = vec![("TAUMINUS_AGENT", request.agent.to_string())];
    if let Some(session) = &request.session {
        env.push(("TAUMINUS_SESSION", session.to_string()));
    }
    Ok(LaunchPlan {
        cli: request.cli,
        mode: (request.mode == AgentMode::Normal || !mode_args.is_empty()).then_some(request.mode),
        argv,
        env,
        status,
    })
}

// A local launch can still be a one-shot command through saved CLI arguments.
fn interactive_yolo_args(cli: AgentCli, args: &[String], worker: bool) -> bool {
    match cli {
        AgentCli::Codex => {
            // Workers already reject bare subcommands. Only a model override
            // is equivalent to an allowed model option under a local grant.
            let mut words = args.iter().map(String::as_str).peekable();
            let checked = std::iter::from_fn(|| {
                let word = words.next()?;
                if worker {
                    let model = |v: &str| v.starts_with("model=") && v.len() > 6;
                    let override_model = match word {
                        "-c" | "--config" => words.next_if(|v| model(v)).is_some(),
                        _ => word
                            .strip_prefix("-c")
                            .or_else(|| word.strip_prefix("--config="))
                            .is_some_and(model),
                    };
                    if override_model {
                        return Some("--model=override");
                    }
                }
                Some(word)
            });
            (worker
                || !args
                    .iter()
                    .take_while(|arg| *arg != "--")
                    .any(|arg| arg == "resume"))
                && tauminus_domain::agent_launch::first_disallowed_codex_arg(checked).is_none()
        }
        AgentCli::ClaudeCode | AgentCli::GeminiCli => match args {
            [] => true,
            [arg] => arg
                .strip_prefix("--model=")
                .is_some_and(|model| !model.is_empty()),
            [flag, model] => {
                (flag == "--model" || (cli == AgentCli::GeminiCli && flag == "-m"))
                    && !model.is_empty()
                    && !model.starts_with('-')
            }
            _ => false,
        },
        AgentCli::OpenCode | AgentCli::Custom => false,
    }
}

/// User arguments admitted for a particular worker CLI.
pub struct WorkerArgs {
    host: HostRef,
    cli: AgentCli,
    args: Vec<String>,
}

impl std::fmt::Debug for WorkerArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerArgs")
            .field("cli", &self.cli)
            .finish_non_exhaustive()
    }
}

impl WorkerArgs {
    /// Check the host's saved arguments and the caller's literal words before accepting a start.
    ///
    /// # Errors
    /// Unreadable settings, invalid arguments or a switch owned by the launcher.
    pub fn from_settings(
        book: &SettingsBook,
        host: HostRef,
        cli: AgentCli,
        caller: Vec<String>,
    ) -> Result<Self, LaunchError> {
        let group = AgentProduct::for_cli(cli)
            .and_then(|product| product.key(Key::ProbeGroup))
            .ok_or(LaunchError::SavedArguments)?;
        let id = match &host {
            HostRef::Local => None,
            HostRef::Saved(id) => Some(id),
        };
        let Ok((Value::Text(raw), _)) = book.get(&format!("agents.{group}Args"), id) else {
            return Err(LaunchError::SavedArguments);
        };
        let mut saved: Vec<String> = if raw.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(&raw).map_err(|_| LaunchError::SavedArguments)?
        };
        // A separator in Settings cannot hide a switch supplied by the caller.
        check_args(cli, &caller, true)?;
        saved.extend(caller);
        check_args(cli, &saved, true)?;
        Ok(Self {
            host,
            cli,
            args: saved,
        })
    }

    /// The same CLI and arguments that were admitted, before local policy is applied.
    #[must_use]
    pub fn into_request(self, folder: String) -> StartRequest {
        StartRequest {
            host: self.host,
            cli: self.cli,
            args: self.args,
            mode: AgentMode::Normal,
            folder: Some(folder),
            executable: None,
            project: None,
        }
    }
}

fn check_args(cli: AgentCli, args: &[String], worker: bool) -> Result<(), LaunchError> {
    use tauminus_domain::agent_launch::{ArgumentError, validate_arg_list};
    validate_arg_list(args).map_err(|why| match why {
        ArgumentError::Count => LaunchError::TooManyArgs,
        ArgumentError::Bytes => LaunchError::ArgsTooLong,
        ArgumentError::Nul => LaunchError::Nul,
    })?;
    match reserved(cli, args, worker) {
        Some(flag) => Err(LaunchError::Reserved { cli, flag }),
        None => Ok(()),
    }
}

/// The flags of one CLI that Tauminus sets or that turn approvals off.
struct Flags {
    long: &'static [&'static str],
    /// Short flags that are reserved.
    short: &'static [char],
    /// Short flags that take a value: the rest of a cluster after one is its
    /// value, not more flags.
    takes_value: &'static [char],
    /// For `-c key=value` and `--config key=value`: reserved key prefixes.
    config: &'static [&'static str],
}

const NONE: Flags = Flags {
    long: &[],
    short: &[],
    takes_value: &[],
    config: &[],
};

fn flags(cli: AgentCli) -> Flags {
    match cli {
        AgentCli::ClaudeCode => Flags {
            long: &[
                "--permission-mode",
                "--session-id",
                "--settings",
                "--dangerously-skip-permissions",
                "--allow-dangerously-skip-permissions",
                "--allowedTools",
                "--allowed-tools",
            ],
            ..NONE
        },
        AgentCli::Codex => Flags {
            long: &[
                "--ask-for-approval",
                "--sandbox",
                "--full-auto",
                "--dangerously-bypass-approvals-and-sandbox",
                "--dangerously-bypass-hook-trust",
                "--yolo",
                "--profile",
            ],
            short: &['a', 's', 'p'],
            takes_value: &['a', 's', 'p', 'c', 'm', 'i', 'C'],
            config: &["approval_policy", "sandbox", "hooks", "profile"],
        },
        AgentCli::GeminiCli => Flags {
            long: &[
                "--approval-mode",
                "--approvalMode",
                "--yolo",
                "--allowed-tools",
                "--allowedTools",
            ],
            short: &['y'],
            takes_value: &['m', 'p', 'i', 'e'],
            ..NONE
        },
        AgentCli::OpenCode => Flags {
            long: &["--auto", "--yolo", "--dangerously-skip-permissions"],
            ..NONE
        },
        AgentCli::Custom => NONE,
    }
}

/// Workers keep the adapter's conversation, working directory and permission policy.
fn worker_flags(cli: AgentCli) -> Flags {
    match cli {
        AgentCli::ClaudeCode => Flags {
            long: &[
                "--print",
                "--resume",
                "--continue",
                "--fork-session",
                "--no-session-persistence",
                "--from-pr",
                "--bg",
                "--background",
                "--cloud",
                "--environment",
                "--teleport",
                "--desktop",
                "--tmux",
                "--worktree",
                "--add-dir",
                "--permission-prompt-tool",
                "--permission-prompts",
            ],
            short: &['p', 'r', 'c', 'w'],
            ..NONE
        },
        AgentCli::Codex => Flags {
            long: &[
                "--approve-for-me",
                "--not-so-yolo",
                "--approvals-reviewer",
                "--cloud",
                "--env",
                "--remote",
                "--remote-auth-token-env",
                "--trust",
                "--ignore-rules",
                "--ignore-user-config",
                "--last",
                "--ephemeral",
                "--cd",
                "--worktree",
                "--add-dir",
            ],
            short: &['C'],
            takes_value: &['o'],
            config: &["approvals_reviewer", "default_permissions", "permissions"],
        },
        AgentCli::GeminiCli => Flags {
            long: &[
                "--resume",
                "--worktree",
                "--include-directories",
                "--includeDirectories",
            ],
            short: &['r', 'w'],
            takes_value: &['o'],
            ..NONE
        },
        AgentCli::OpenCode => Flags {
            long: &["--session", "--continue", "--fork", "--server"],
            short: &['s', 'c'],
            takes_value: &['m', 'f', 'p', 'u'],
            ..NONE
        },
        AgentCli::Custom => NONE,
    }
}

fn codex_value_option(name: &str) -> bool {
    matches!(
        name,
        "--config"
            | "--enable"
            | "--disable"
            | "--image"
            | "--model"
            | "--local-provider"
            | "--web-search"
            | "--service-tier"
            | "--reasoning-summary"
            | "--verbosity"
            | "--effort"
            | "--thread-source"
            | "--cyber-access-program"
            | "--output-schema"
            | "--color"
            | "--output-last-message"
    )
}

// Value options in `opencode --help` and `opencode run --help`.
fn opencode_value_option(name: &str) -> bool {
    matches!(
        name,
        "--log-level"
            | "--port"
            | "--hostname"
            | "--mdns-domain"
            | "--cors"
            | "--model"
            | "--prompt"
            | "--agent"
            | "--replay-limit"
            | "--command"
            | "--format"
            | "--file"
            | "--title"
            | "--attach"
            | "--password"
            | "--username"
            | "--dir"
            | "--variant"
    )
}

/// The first reserved flag, command or argument kind. Never echo a project path.
fn reserved(cli: AgentCli, args: &[String], worker: bool) -> Option<String> {
    let flags = flags(cli);
    let extra = if worker { worker_flags(cli) } else { NONE };
    let codex = worker && cli == AgentCli::Codex;
    let opencode = worker && cli == AgentCli::OpenCode;
    let mut value_next = false;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            // OpenCode run appends every word after -- to the message.
            return (opencode && words.next().is_some()).then(|| "positional argument".into());
        }
        // An option-looking word must still go through the reserved flag checks.
        let is_value = std::mem::take(&mut value_next);
        if let Some(long) = word.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            let name = format!("--{name}");
            if flags.long.contains(&name.as_str()) || extra.long.contains(&name.as_str()) {
                return Some(name);
            }
            if name == "--config" && !flags.config.is_empty() {
                let value = value.or_else(|| words.clone().next().map(String::as_str));
                if config_reserved(&flags, &extra, value) {
                    // The name only: the value can hold a secret.
                    return Some(name);
                }
            }
            value_next = value.is_none()
                && ((codex && codex_value_option(&name))
                    || (opencode && opencode_value_option(&name)));
        } else if let Some(cluster) = word.strip_prefix('-').filter(|s| !s.is_empty()) {
            for (at, letter) in cluster.char_indices() {
                if flags.short.contains(&letter) || extra.short.contains(&letter) {
                    return Some(format!("-{letter}"));
                }
                if letter == 'c' && !flags.config.is_empty() {
                    let rest = &cluster[at + 1..];
                    let value = if rest.is_empty() {
                        words.clone().next().map(String::as_str)
                    } else {
                        Some(rest.strip_prefix('=').unwrap_or(rest))
                    };
                    if config_reserved(&flags, &extra, value) {
                        return Some("-c".to_owned());
                    }
                }
                if flags.takes_value.contains(&letter) || extra.takes_value.contains(&letter) {
                    value_next = (codex || opencode) && at + 1 == cluster.len();
                    break;
                }
            }
        } else if !is_value {
            if opencode {
                return Some("positional argument".into());
            }
            if codex && codex_command(word) {
                return Some(word.clone());
            }
        }
    }
    None
}

/// Whether a `key=value` override sets a reserved key. A missing value
/// is left to the CLI, which refuses it.
fn config_reserved(flags: &Flags, extra: &Flags, value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let key = value.split_once('=').map_or(value, |(key, _)| key);
        // TOML lets a key be quoted or spaced around its dots.
        let key: String = key
            .chars()
            .filter(|c| !matches!(c, '"' | '\'') && !c.is_whitespace())
            .collect();
        flags
            .config
            .iter()
            .chain(extra.config)
            .any(|prefix| key.starts_with(*prefix))
    })
}

/// What checking an agent again found, after a launch failed with not found
/// (9.1-R2). The executable and the arguments are both checked again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recheck {
    /// Found again, and the request plans with it: ready to retry, at the
    /// same place or `moved` to a new executable.
    Ready {
        agent: FoundAgent,
        plan: LaunchPlan,
        moved: bool,
    },
    /// Found again, but the plan is refused: a malformed executable, or
    /// arguments the planner refuses.
    Refused {
        agent: FoundAgent,
        error: LaunchError,
    },
    /// Checked, and the agent is gone from the host.
    NotInstalled(LaunchError),
    /// The check itself failed; the last known facts stay.
    Failed(InventoryError),
    /// A custom command is not in preflight: the user checks its path.
    NotChecked,
}

/// Plans launches from the host's inventory.
#[derive(Clone)]
pub struct Launcher {
    inventory: Arc<dyn AgentInventory>,
}

impl std::fmt::Debug for Launcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Launcher").finish_non_exhaustive()
    }
}

impl Launcher {
    #[must_use]
    pub fn new(inventory: Arc<dyn AgentInventory>) -> Self {
        Self { inventory }
    }

    async fn plan_installed(
        &self,
        found: &FoundAgent,
        request: &LaunchRequest,
        worker: bool,
    ) -> Result<LaunchPlan, LaunchError> {
        if request.mode == AgentMode::Yolo
            && (!supports_yolo(request.cli, found)
                || !self.inventory.yolo_allowed(request.cli, found).await)
        {
            return Err(LaunchError::UnverifiedElevation);
        }
        build_plan(&found.executable, request, worker)
    }

    /// Plans a worker using the same inventory, host and executable checks.
    ///
    /// # Errors
    /// Returns the errors of [`Self::plan`] or a worker argument error.
    pub async fn plan_worker(
        &self,
        host: &HostRef,
        host_name: &str,
        request: &LaunchRequest,
    ) -> Result<LaunchPlan, LaunchError> {
        self.plan_for(host, host_name, request, true).await
    }

    /// Plans from stored inventory.
    ///
    /// # Errors
    /// [`LaunchError::NotInstalled`] when the agent is absent from the
    /// host's inventory, [`LaunchError::Inventory`] when it cannot be read,
    /// and [`LaunchError`] for an unsupported policy or invalid arguments.
    pub async fn plan(
        &self,
        host: &HostRef,
        host_name: &str,
        request: &LaunchRequest,
    ) -> Result<LaunchPlan, LaunchError> {
        self.plan_for(host, host_name, request, false).await
    }

    async fn plan_for(
        &self,
        host: &HostRef,
        host_name: &str,
        request: &LaunchRequest,
        worker: bool,
    ) -> Result<LaunchPlan, LaunchError> {
        check_mode(host, request.cli, request.mode)?;
        if request.cli == AgentCli::Custom {
            let executable = request.executable.as_deref().unwrap_or_default();
            if !executable.is_empty() && !custom_executable(executable, request.family) {
                return Err(LaunchError::BadCustomExecutable);
            }
            return plan(executable, request);
        }
        match self.inventory.find(host, request.cli).await? {
            Some(found) => self.plan_installed(&found, request, worker).await,
            None => Err(not_installed(request.cli, host_name)),
        }
    }

    /// After a launch of `request` failed with not found: checks that one
    /// agent on the host again, once, then plans the request again with what
    /// it found. `tried` is the missing executable.
    pub async fn recheck(
        &self,
        host: &HostRef,
        host_name: &str,
        request: &LaunchRequest,
        tried: &str,
    ) -> Recheck {
        let cli = request.cli;
        if cli == AgentCli::Custom {
            return Recheck::NotChecked;
        }
        match self.inventory.refresh(host, cli).await {
            Ok(Some(agent)) => {
                if let Err(error) = check_mode(host, cli, request.mode) {
                    return Recheck::Refused { agent, error };
                }
                match self.plan_installed(&agent, request, false).await {
                    Ok(plan) => Recheck::Ready {
                        moved: agent.executable != tried
                            && plan.argv.first().is_none_or(|path| path != tried),
                        agent,
                        plan,
                    },
                    Err(error) => Recheck::Refused { agent, error },
                }
            }
            Ok(None) => Recheck::NotInstalled(not_installed(cli, host_name)),
            Err(error) => Recheck::Failed(error),
        }
    }
}

fn not_installed(cli: AgentCli, host: &str) -> LaunchError {
    LaunchError::NotInstalled {
        cli,
        host: host.to_owned(),
    }
}

#[cfg(test)]
mod tests;
