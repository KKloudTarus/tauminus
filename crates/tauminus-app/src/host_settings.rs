// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Settings stored on the host (spec 22.2): the default runtime belongs to
//! the host itself, so every device that connects to it reads the same
//! value, and it changes only while the host is connected.
//!
//! The values live in `~/.config/tauminus/host-settings.json` on the saved
//! host, written whole through a temporary file and a rename. Every command
//! runs over a connection that is already open ([`ExecRequest::live_only`]):
//! nothing logs in to a host for a setting, and a host that is not connected
//! refuses the change with [`HostSettingsError::Offline`] before anything is
//! stored anywhere.
//!
//! The device's [`SettingsBook`] keeps a copy of the host's values in the
//! host's scope, so new sessions and an offline Settings dialog still use
//! the last value read. A change reaches the host first and the copy only
//! after the host saved it; [`HostSettings::refresh`] replaces the copy with
//! what the host holds now, which is how a second device sees an edit.
//!
//! A host's value that is removed stays in the file as `null`, so every
//! device tells a deliberate removal from a setting the host has never
//! held. A device that still has its own value from before settings moved
//! to the host (an override in its book) and finds the setting absent from
//! the host's file moves that value to the host on its first read, rather
//! than dropping it; a `null` clears the device's copy instead.
//!
//! Ids this build does not know stay in the file as read, so an older device
//! never erases a value that a newer one saved. Two devices that change the
//! file at the same moment race on the rename: the last one wins, and each
//! keeps the value it wrote until its next refresh.
//!
//! Complexity: one exec per read, two per change (read, then write), each
//! bounded by [`TIMEOUT`] and [`MAX_FILE`] bytes.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value as Json};
use tauminus_domain::settings::{Kind, STORED_ON_HOST, Scope, Value, ValueSource, stored_on_host};
use tauminus_domain::{HostId, HostRef};
use thiserror::Error;

use crate::ports::{ExecError, ExecRequest, HostExec};
use crate::settings::{SettingsBook, SettingsBookError, check_value};

/// Largest host file read or written, in bytes.
pub const MAX_FILE: usize = 64 * 1024;
/// How long one read or write on the host may take.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The version this build writes, and the newest it reads.
const VERSION: u64 = 1;

/// Prints the file, or nothing when the host has none yet.
pub(crate) const READ: &str =
    r#"f="$HOME/.config/tauminus/host-settings.json"; if [ -f "$f" ]; then cat -- "$f"; fi"#;
/// Replaces the file with standard input, through a temporary file in the
/// same folder, so a reader never sees half of it.
pub(crate) const WRITE: &str = concat!(
    r#"umask 077; d="$HOME/.config/tauminus"; mkdir -p -- "$d" || exit 1; "#,
    r#"t="$d/.host-settings.json.$$"; "#,
    r#"if cat > "$t" && mv -f -- "$t" "$d/host-settings.json"; then exit 0; fi; "#,
    r#"rm -f -- "$t"; exit 1"#,
);

#[derive(Debug, Error)]
pub enum HostSettingsError {
    #[error("{0} is not stored on the host")]
    NotStoredOnHost(String),
    /// No connection to the host is open. Nothing was stored.
    #[error("the host is not connected. Connect to it to change a setting stored on the host")]
    Offline,
    #[error("the host's settings could not be read: {0}")]
    Unreadable(String),
    #[error("the host's settings could not be saved: {0}")]
    Unwritable(String),
    #[error(transparent)]
    Book(#[from] SettingsBookError),
}

/// Reads and changes the settings stored on saved hosts.
pub struct HostSettings {
    exec: Arc<dyn HostExec>,
}

impl std::fmt::Debug for HostSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostSettings").finish_non_exhaustive()
    }
}

impl HostSettings {
    #[must_use]
    pub fn new(exec: Arc<dyn HostExec>) -> Self {
        Self { exec }
    }

    /// Replaces `book`'s copy of the values stored on `host` with what the
    /// host holds now. A setting the host has never held, absent from its
    /// file, takes the device's own value when the book has one: that value
    /// was set before settings moved to the host, and is written to the host
    /// now instead of being lost. A `null` is a removal and clears the copy.
    /// A value the host holds that does not fit its setting leaves the copy
    /// as it is.
    ///
    /// # Errors
    /// [`HostSettingsError::Offline`] when the host is not connected, and
    /// the book is left as it was; the other variants when the host could
    /// not be read or the book could not save the copy.
    pub async fn refresh(
        &self,
        book: &SettingsBook,
        host: &HostId,
    ) -> Result<(), HostSettingsError> {
        let file = self.read(host).await?;
        let mut unmoved = Vec::new();
        for id in STORED_ON_HOST {
            let (current, source) = book.get(id, Some(host)).map_err(SettingsBookError::from)?;
            match file.get(*id) {
                // Never held by the host: the device's own value moves there.
                None if source == ValueSource::Host => unmoved.push((*id, current)),
                None => {}
                Some(Json::Null) if source == ValueSource::Host => {
                    book.clear_override(host, id).await?;
                }
                Some(Json::Null) => {}
                Some(json) => match decode(book, id, json) {
                    Some(value) if source != ValueSource::Host || current != value => {
                        book.write(&Scope::Host(host.clone()), id, value).await?;
                    }
                    _ => {}
                },
            }
        }
        if !unmoved.is_empty() {
            // Another device may have stored or removed it since the read:
            // what the host holds then wins.
            self.change(host, |file| {
                for (id, value) in &unmoved {
                    if !file.contains_key(*id) {
                        file.insert((*id).to_owned(), encode(value));
                    }
                }
            })
            .await?;
        }
        Ok(())
    }

    /// Sets `id` on `host` to `value`, or removes the host's value when it is
    /// `None` so the host inherits the App value again. The host saves it
    /// first; `book` changes only after that.
    ///
    /// # Errors
    /// [`HostSettingsError::NotStoredOnHost`] for another setting,
    /// [`HostSettingsError::Book`] for a value that does not fit,
    /// [`HostSettingsError::Offline`] when the host is not connected; in
    /// each case nothing is stored. The other variants when the host could
    /// not be read or saved.
    pub async fn write(
        &self,
        book: &SettingsBook,
        host: &HostId,
        id: &str,
        value: Option<Value>,
    ) -> Result<(), HostSettingsError> {
        if !stored_on_host(id) {
            return Err(HostSettingsError::NotStoredOnHost(id.to_owned()));
        }
        if let Some(value) = &value {
            let def = book
                .registry()
                .get(id)
                .ok_or_else(|| HostSettingsError::NotStoredOnHost(id.to_owned()))?;
            check_value(def, value).map_err(SettingsBookError::from)?;
        }
        self.change(host, |file| {
            // A removal stays as null, so other devices clear their copy.
            let json = value.as_ref().map_or(Json::Null, encode);
            file.insert(id.to_owned(), json);
        })
        .await?;
        match value {
            Some(value) => book.write(&Scope::Host(host.clone()), id, value).await?,
            None => book.clear_override(host, id).await?,
        }
        Ok(())
    }

    /// Removes the host's values of every setting of `group` stored on the
    /// host, as a group reset in the host's scope does. A group with none
    /// asks nothing of the host.
    ///
    /// # Errors
    /// As [`write`](Self::write).
    pub async fn reset_group(
        &self,
        book: &SettingsBook,
        host: &HostId,
        group: &str,
    ) -> Result<(), HostSettingsError> {
        let ids: Vec<&str> = STORED_ON_HOST
            .iter()
            .copied()
            .filter(|id| {
                book.registry()
                    .get(id)
                    .is_some_and(|def| def.group == group)
            })
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        self.change(host, |file| {
            for id in &ids {
                file.insert((*id).to_owned(), Json::Null);
            }
        })
        .await?;
        for id in ids {
            book.clear_override(host, id).await?;
        }
        Ok(())
    }

    /// The host's settings object, empty when the host has no file yet.
    async fn read(&self, host: &HostId) -> Result<Map<String, Json>, HostSettingsError> {
        let output = self
            .run(host, READ, None)
            .await
            .map_err(|error| failed(&error, HostSettingsError::Unreadable))?;
        if output.code != Some(0) || output.truncated || output.stopped_at_cap {
            return Err(HostSettingsError::Unreadable(if output.code == Some(0) {
                format!("the file is larger than {} KiB", MAX_FILE / 1024)
            } else {
                "the host could not read the file".to_owned()
            }));
        }
        parse(&output.stdout)
    }

    /// Reads the host's file, changes it with `edit`, and writes it back.
    async fn change(
        &self,
        host: &HostId,
        edit: impl FnOnce(&mut Map<String, Json>),
    ) -> Result<(), HostSettingsError> {
        let mut file = self.read(host).await?;
        edit(&mut file);
        let mut doc = Map::new();
        doc.insert("version".to_owned(), Json::from(VERSION));
        doc.insert("settings".to_owned(), Json::Object(file));
        let bytes = serde_json::to_vec_pretty(&Json::Object(doc))
            .map_err(|error| HostSettingsError::Unwritable(error.to_string()))?;
        if bytes.len() > MAX_FILE {
            return Err(HostSettingsError::Unwritable(format!(
                "the file would be larger than {} KiB",
                MAX_FILE / 1024
            )));
        }
        let output = self
            .run(host, WRITE, Some(bytes))
            .await
            .map_err(|error| failed(&error, HostSettingsError::Unwritable))?;
        if output.code != Some(0) {
            return Err(HostSettingsError::Unwritable(
                "the host could not replace the file".to_owned(),
            ));
        }
        Ok(())
    }

    async fn run(
        &self,
        host: &HostId,
        script: &str,
        stdin: Option<Vec<u8>>,
    ) -> Result<crate::ports::ExecOutput, ExecError> {
        let mut request = ExecRequest::new(vec!["sh".into(), "-c".into(), script.into()])
            .limited(MAX_FILE, TIMEOUT)
            .with_stderr(1024);
        if let Some(stdin) = stdin {
            request = request.with_stdin(stdin);
            request.atomic_stdin = true;
        }
        // A setting never logs in to a host: not connected is a refusal.
        request.live_only = true;
        self.exec.run(&HostRef::Saved(host.clone()), request).await
    }
}

/// An exec error as the caller's kind: a host with no open connection is
/// [`HostSettingsError::Offline`], whatever the step.
fn failed(error: &ExecError, kind: fn(String) -> HostSettingsError) -> HostSettingsError {
    match error {
        ExecError::Unreachable(_) if !error.is_busy() => HostSettingsError::Offline,
        other => kind(other.to_string()),
    }
}

/// The `settings` object of the file's text. Empty text is an empty object.
fn parse(text: &[u8]) -> Result<Map<String, Json>, HostSettingsError> {
    if text.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    let unreadable = || HostSettingsError::Unreadable("the file is not valid".to_owned());
    let Json::Object(mut doc) = serde_json::from_slice(text).map_err(|_| unreadable())? else {
        return Err(unreadable());
    };
    match doc.get("version") {
        None => {}
        Some(version) if version.as_u64().is_some_and(|v| v <= VERSION) => {}
        Some(_) => {
            return Err(HostSettingsError::Unreadable(
                "the file was written by a newer version of Tauminus".to_owned(),
            ));
        }
    }
    match doc.remove("settings") {
        None => Ok(Map::new()),
        Some(Json::Object(settings)) => Ok(settings),
        Some(_) => Err(unreadable()),
    }
}

fn encode(value: &Value) -> Json {
    match value {
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::from(*i),
        Value::Text(t) | Value::Opaque(t) => Json::String(t.clone()),
    }
}

/// `json` as a value of `id`, or `None` when it does not fit the setting.
fn decode(book: &SettingsBook, id: &str, json: &Json) -> Option<Value> {
    let def = book.registry().get(id)?;
    let value = match (&def.kind, json) {
        (Kind::Bool, Json::Bool(b)) => Value::Bool(*b),
        (Kind::Int { .. }, Json::Number(n)) => Value::Int(n.as_i64()?),
        (Kind::Choice(_) | Kind::Text { .. }, Json::String(t)) => Value::Text(t.clone()),
        _ => return None,
    };
    check_value(def, &value).ok().map(|()| value)
}

#[cfg(test)]
mod tests;
