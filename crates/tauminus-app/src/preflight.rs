// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicit, read-only checks. Launcher, Settings and Host tools all read this inventory.

use crate::ports::{BoxFuture, EXEC_OUTPUT, EXEC_TIMEOUT, ExecRequest, HostExec};
use crate::state::StateError;
use std::fmt::Write as _;
use std::sync::Arc;
use tauminus_domain::preflight::{CheckStatus, Discovery, HostInventory, ProbeResult, SignIn};
use tauminus_domain::{HostRef, OsFamily};

mod scripts;

/// Facts one probe group may hold. The shells group lists every candidate name and every
/// absolute /etc/shells entry by path, so 22 names can each appear under two paths.
pub const MAX_RECORDS: usize = 64;

/// The account database had no entry: the login shell is only the unverified `$SHELL`.
pub const ACCOUNT_MISSING: &str = "no account entry: the login shell is unverified";

const ACCOUNT_CAP: &str = "account lookup output exceeded the capture limit";

const TOOL_CAP: &str = "tool output exceeded the capture limit";

pub trait InventoryStore: Send + Sync + 'static {
    fn get<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>>;
    fn put<'a>(
        &'a self,
        host: &'a HostRef,
        inventory: &'a HostInventory,
        checked_ms: i64,
    ) -> BoxFuture<'a, Result<(), StateError>>;
}

/// Names the login a saved host would use right now. Facts are valid only for the
/// binding they were observed under, so every read and write compares against it.
pub trait HostBindings: Send + Sync + 'static {
    /// `Ok(None)` for This computer. `Err` when the saved host cannot be resolved.
    fn current<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<Option<String>, String>>;
}

pub struct Preflight {
    exec: Arc<dyn HostExec>,
    store: Arc<dyn InventoryStore>,
    bindings: Arc<dyn HostBindings>,
    /// Serializes refresh and preference changes, so an old refresh cannot undo a choice.
    writer: tokio::sync::Mutex<()>,
}

impl Preflight {
    pub fn new(
        exec: Arc<dyn HostExec>,
        store: Arc<dyn InventoryStore>,
        bindings: Arc<dyn HostBindings>,
    ) -> Self {
        Self {
            exec,
            store,
            bindings,
            writer: tokio::sync::Mutex::new(()),
        }
    }

    /// Facts recorded for another endpoint or account are never returned.
    pub async fn inventory_get(&self, host: &HostRef) -> Result<HostInventory, StateError> {
        let stored = self.store.get(host).await?;
        Ok(match self.bindings.current(host).await {
            Ok(current) => Self::bound(stored, current),
            Err(_) => HostInventory::default(),
        })
    }

    fn bound(stored: HostInventory, current: Option<String>) -> HostInventory {
        if stored.host_binding == current {
            stored
        } else {
            HostInventory {
                host_binding: current,
                ..HostInventory::default()
            }
        }
    }

    async fn still_current(&self, host: &HostRef, binding: Option<&str>) -> Result<(), StateError> {
        match self.bindings.current(host).await {
            Ok(current) if current.as_deref() == binding => Ok(()),
            _ => Err(StateError::Invalid {
                what: "host check",
                why: "the saved host changed while the check ran",
            }),
        }
    }

    /// Caller supplies the transport's known family, never a shell name guessed from PATH.
    pub async fn preflight_run(
        &self,
        host: &HostRef,
        family: OsFamily,
        checked_ms: i64,
    ) -> Result<HostInventory, StateError> {
        self.run_bound(host, family, checked_ms, None).await
    }

    pub async fn run_bound(
        &self,
        host: &HostRef,
        family: OsFamily,
        checked_ms: i64,
        binding: Option<String>,
    ) -> Result<HostInventory, StateError> {
        self.run_with(host, family, checked_ms, binding, &*self.exec)
            .await
    }

    pub async fn run_with(
        &self,
        host: &HostRef,
        family: OsFamily,
        checked_ms: i64,
        binding: Option<String>,
        exec: &dyn HostExec,
    ) -> Result<HostInventory, StateError> {
        let _guard = self.writer.lock().await;
        // A lease taken for an endpoint that was edited since never writes.
        self.still_current(host, binding.as_deref()).await?;
        let mut inventory = self.store.get(host).await?;
        if inventory.host_binding != binding {
            inventory = HostInventory::default();
        }
        inventory.host_binding = binding;
        for group in scripts::GROUPS {
            let mut request = ExecRequest::new(scripts::argv(family, group));
            // Checks use an already-authorized SSH lease and never prompt or log in.
            request.live_only = true;
            let checked = if family == OsFamily::Windows && matches!(host, HostRef::Saved(_)) {
                let result = ProbeResult {
                    group: group.to_owned(),
                    status: CheckStatus::Unsupported,
                    reason: Some(
                        "SSH execution on a Windows login shell is not supported".to_owned(),
                    ),
                    checked_ms,
                    observed_ms: inventory.probe(group).and_then(|p| p.observed_ms),
                    data: inventory
                        .probe(group)
                        .map(|p| p.data.clone())
                        .unwrap_or_default(),
                };
                if let Some(i) = inventory.probes.iter().position(|p| p.group == group) {
                    inventory.probes[i] = result;
                } else {
                    inventory.probes.push(result);
                }
                continue;
            } else {
                tokio::time::timeout(EXEC_TIMEOUT, exec.run(host, request)).await
            };
            let parsed = match checked {
                Err(_) => Err("probe exceeded 15 s".to_owned()),
                Ok(Err(e)) => Err(e.to_string()),
                Ok(Ok(output)) if output.truncated || output.stdout.len() > EXEC_OUTPUT => {
                    Err("probe output exceeded 1 MiB".to_owned())
                }
                Ok(Ok(output)) if output.code != Some(0) => {
                    Err(format!("probe exited with {:?}", output.code))
                }
                Ok(Ok(output)) => parse(group, &output.stdout),
            };
            let previous = inventory.probes.iter().position(|p| p.group == group);
            let parsed = parsed.map(|(status, reason, mut data)| {
                // An unverified fallback never replaces a login shell verified before.
                if reason.as_deref() == Some(ACCOUNT_MISSING)
                    && let Some(i) = previous
                {
                    for shell in &mut data {
                        shell.login = inventory.probes[i]
                            .data
                            .iter()
                            .any(|old| old.path == shell.path && old.login);
                    }
                }
                (status, reason, data)
            });
            let result = match parsed {
                Ok((status, reason, data)) => ProbeResult {
                    group: group.to_owned(),
                    status,
                    reason,
                    data,
                    checked_ms,
                    observed_ms: Some(checked_ms),
                },
                Err(reason) => ProbeResult {
                    group: group.to_owned(),
                    status: CheckStatus::Failed,
                    reason: Some(reason),
                    checked_ms,
                    observed_ms: previous.and_then(|i| inventory.probes[i].observed_ms),
                    data: previous
                        .map(|i| inventory.probes[i].data.clone())
                        .unwrap_or_default(),
                },
            };
            if let Some(i) = previous {
                inventory.probes[i] = result;
            } else {
                inventory.probes.push(result);
            }
        }
        // A failed shell check keeps the preference and last known data. A successful
        // check that proves it absent clears the preference for the next terminal.
        if let Some(shells) = inventory.probe("shells")
            && shells.status != CheckStatus::Failed
            && inventory
                .default_shell
                .as_ref()
                .is_some_and(|path| !shells.data.iter().any(|s| &s.path == path))
        {
            inventory.default_shell = None;
        }
        self.still_current(host, inventory.host_binding.as_deref())
            .await?;
        self.store.put(host, &inventory, checked_ms).await?;
        Ok(inventory)
    }

    /// Records transport/family-discovery failure through the same inventory path.
    /// `attempted` is the binding of the login the check resolved, taken from the same
    /// lookup that built its lease, never from a second one. A failure for a binding the
    /// host no longer has is discarded, so it never lands on another endpoint's facts.
    /// An unresolved binding is reported in the result and never stored.
    pub async fn failed(
        &self,
        host: &HostRef,
        reason: &str,
        checked_ms: i64,
        attempted: Result<Option<String>, String>,
    ) -> Result<HostInventory, StateError> {
        let _guard = self.writer.lock().await;
        let stored = self.store.get(host).await?;
        let resolved = attempted.is_ok();
        let mut inventory = match attempted {
            Ok(attempted) => {
                self.still_current(host, attempted.as_deref()).await?;
                Self::bound(stored, attempted)
            }
            Err(_) => HostInventory::default(),
        };
        for group in scripts::GROUPS {
            if let Some(probe) = inventory.probes.iter_mut().find(|p| p.group == group) {
                probe.status = CheckStatus::Failed;
                probe.reason = Some(reason.to_owned());
                probe.checked_ms = checked_ms;
            } else {
                inventory.probes.push(ProbeResult {
                    group: group.to_owned(),
                    status: CheckStatus::Failed,
                    reason: Some(reason.to_owned()),
                    checked_ms,
                    observed_ms: None,
                    data: Vec::new(),
                });
            }
        }
        // An unresolvable host has no binding to file the result under.
        if resolved {
            self.store.put(host, &inventory, checked_ms).await?;
        }
        Ok(inventory)
    }

    pub async fn set_default_shell(
        &self,
        host: &HostRef,
        path: &str,
        checked_ms: i64,
    ) -> Result<HostInventory, StateError> {
        if !tauminus_domain::preflight::can_host_terminal(path) {
            return Err(StateError::Invalid {
                what: "default shell",
                why: "this program exits at once and cannot host a terminal",
            });
        }
        let _guard = self.writer.lock().await;
        let mut inventory = self.store.get(host).await?;
        self.still_current(host, inventory.host_binding.as_deref())
            .await?;
        if inventory
            .probe("shells")
            .is_none_or(|p| p.status != CheckStatus::Found)
            || inventory.shell(path).is_none()
        {
            return Err(StateError::Invalid {
                what: "default shell",
                why: "not a valid discovered shell",
            });
        }
        inventory.default_shell = Some(path.to_owned());
        self.store.put(host, &inventory, checked_ms).await?;
        Ok(inventory)
    }
}

/// What the account lookup outcome of the shells probe means: `Ok(true)` when there is no
/// entry (the login shell is unverified), `Ok(false)` for a verified entry, and an error when
/// the lookup failed or overflowed, which fails the group.
fn account_outcome(outcome: &str) -> Result<bool, String> {
    match outcome {
        "found" => Ok(false),
        "missing" => Ok(true),
        "overflow" => Err(ACCOUNT_CAP.to_owned()),
        _ => Err("the account lookup failed".to_owned()),
    }
}

/// The status a trailer `text\u{1f}status\u{1f}` carries, when the text has one.
fn trailer_status(text: &str) -> Option<&str> {
    text.strip_suffix('\u{1f}')?
        .rsplit_once('\u{1f}')
        .map(|(_, status)| status)
}

/// Why a tool did not run to an answer: output over the cap, the deadline, a file type
/// or path the launcher refuses, or a process that did not start. An exit code is not one.
fn launch_failure(status: &str) -> Option<String> {
    match status {
        scripts::OVER_CAP => Some(TOOL_CAP.to_owned()),
        "timed-out" => Some("tool did not answer within the 10 s deadline".to_owned()),
        "not-runnable" => Some("tool cannot be run: unsupported file type or path".to_owned()),
        "spawn-failed" => Some("tool could not be started".to_owned()),
        "blocked-by-policy" => Some(
            "the PowerShell execution policy does not allow running this script shim".to_owned(),
        ),
        _ => None,
    }
}

/// The version text of a record's fourth field. A trailer `\u{1f}status\u{1f}` carries the
/// exit status of the version command.
fn version_of(field: Option<&str>) -> Result<&str, String> {
    let Some((version, status)) = field.and_then(|field| field.rsplit_once('\u{1f}')) else {
        return Ok(field.unwrap_or(""));
    };
    if !status.is_empty() {
        return Err("invalid version status".to_owned());
    }
    let (version, status) = version
        .rsplit_once('\u{1f}')
        .ok_or("invalid version status")?;
    if status == "blocked-by-policy" {
        // PowerShell's own refusal, in its own words.
        let said: String = version.trim().chars().take(200).collect();
        return Err(format!(
            "the PowerShell execution policy does not allow running this script shim: {said}"
        ));
    }
    if let Some(why) = launch_failure(status) {
        return Err(why);
    }
    if let Some(code) = status.strip_prefix("soft-") {
        // A shell that may reject the flag: a nonzero exit means it has no version
        // command, which is not a failure. Overflow was judged above.
        return Ok(if code == "0" { version.trim() } else { "" });
    }
    if status != "0" {
        return Err(format!("version check exited with {status}"));
    }
    Ok(version.trim())
}

/// Fixed scripts emit tab-separated records; arbitrary CLI output is confined to
/// a single sanitized version field. Unexpected output fails closed.
fn parse(
    group: &str,
    bytes: &[u8],
) -> Result<(CheckStatus, Option<String>, Vec<Discovery>), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "probe output is not UTF-8")?;
    let mut records = Vec::new();
    let mut unsupported = None;
    let mut account_missing = false;
    for line in text.lines() {
        if let Some(reason) = line.strip_prefix("unsupported\t") {
            unsupported = Some(reason.to_owned());
            continue;
        }
        let fields: Vec<_> = line.split('\t').collect();
        if fields.len() == 3 && fields[0] == "account" {
            // The account lookup outcome. Not a fact, but it decides the group.
            account_missing |= account_outcome(fields[1])?;
            continue;
        }
        if fields.len() == 3 && fields[0] == "auth" {
            let fact = records
                .iter_mut()
                .find(|d: &&mut Discovery| d.name == fields[1])
                .ok_or("auth before executable")?;
            let auth = fields[2];
            if let Some(status) = trailer_status(auth)
                && let Some(why) = launch_failure(status)
            {
                return Err(why);
            }
            fact.signed_in = if auth.contains("Not logged in")
                || auth.contains("\"loggedIn\":false")
                || auth.contains("\"loggedIn\": false")
            {
                SignIn::SignedOut
            } else if auth.contains("Logged in")
                || auth.contains("\"loggedIn\":true")
                || auth.contains("\"loggedIn\": true")
            {
                SignIn::SignedIn
            } else {
                SignIn::Unknown
            };
            continue;
        }
        let version = version_of(fields.get(3).copied())?;

        if fields.len() != 6
            || fields[0] != "found"
            || fields[1].is_empty()
            || fields[2].is_empty()
            || fields.iter().any(|f| f.len() > 4096)
            || records.len() >= MAX_RECORDS
        {
            return Err("invalid probe record".to_owned());
        }
        if group == "shells" && !tauminus_domain::preflight::can_host_terminal(fields[2]) {
            // Listed by the host, but not a shell a terminal can run.
            continue;
        }
        let signed_in = match fields[4] {
            "yes" => SignIn::SignedIn,
            "no" => SignIn::SignedOut,
            "unknown" => SignIn::Unknown,
            _ => return Err("invalid sign-in state".to_owned()),
        };
        let login = match fields[5] {
            "yes" => true,
            "no" => false,
            _ => return Err("invalid login-shell state".to_owned()),
        };
        records.push(Discovery {
            name: fields[1].to_owned(),
            path: fields[2].to_owned(),
            version: (!version.is_empty()).then(|| version.to_owned()),
            signed_in,
            login,
            args: if group == "shells"
                && !fields[2].to_ascii_lowercase().ends_with(".exe")
                && !scripts::NO_LOGIN_FLAG.contains(&fields[1])
            {
                vec!["-l".to_owned()]
            } else {
                Vec::new()
            },
        });
    }
    if let Some(reason) = unsupported {
        return Ok((CheckStatus::Unsupported, Some(reason), records));
    }
    if records.is_empty() && matches!(group, "os" | "access") {
        return Err("required host facts were not reported".to_owned());
    }
    if records.is_empty() {
        Ok((
            CheckStatus::NotFound,
            Some("not installed".to_owned()),
            records,
        ))
    } else {
        Ok((
            CheckStatus::Found,
            account_missing.then(|| ACCOUNT_MISSING.to_owned()),
            records,
        ))
    }
}

#[cfg(test)]
mod tests;

impl std::fmt::Debug for Preflight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Preflight").finish_non_exhaustive()
    }
}

/// No credentials enter the inventory. Bind launch options to the resolved
/// endpoint/account and identity, including route/auth configuration.
pub fn login_binding(login: &crate::Login) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{:?}{:?}", login.target, login.identity).as_bytes());
    digest
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            write!(text, "{byte:02x}").expect("formatting a String cannot fail");
            text
        })
}
